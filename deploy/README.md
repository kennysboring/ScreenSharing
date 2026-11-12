# Deploy: signaling server and coturn on one EC2 instance

One instance (sa-east-1, `t3.micro`, Debian 13 or Ubuntu 24.04, amd64) runs the signaling
server (HTTPS on 443, the ACME challenge on 80) and coturn (TURN relay). The streamer stays on
your PC; viewers open `https://<ELASTIC_IP>/room/<id>`.

Nothing here creates AWS resources: do that in the console, in the order below. No file here
holds a secret; secrets are generated on the instance and live only in `/etc/credstore`.

## Files

| File | Goes to |
|---|---|
| `systemd/signaling-server.service` | `/etc/systemd/system/` |
| `systemd/signaling.env.example` | `/etc/screensharing/signaling.env` (fill in the IP) |
| `systemd/cert-expiry-check.{service,timer}` | `/etc/systemd/system/` |
| `systemd/traffic-cutoff.{service,timer}` | `/etc/systemd/system/` (set `TRAFFIC_IFACE`) |
| `coturn/turnserver.conf.template` | `/etc/coturn/turnserver.conf.template` (fill in the IPs) |
| `coturn/coturn-screensharing.conf` | `/etc/systemd/system/coturn.service.d/screensharing.conf` |
| `scripts/*.sh` | `/usr/local/lib/screensharing/` (mode 0755, owner root) |

## Security group (inbound)

| Port | Source | For |
|---|---|---|
| TCP 443 | 0.0.0.0/0 | viewer page, POST /rooms, WebSockets (TLS) |
| TCP 80 | 0.0.0.0/0 | only the ACME http-01 challenge |
| UDP 3478 | 0.0.0.0/0 | STUN / TURN |
| TCP 3478 | 0.0.0.0/0 | TURN over TCP (networks that block UDP) |
| TCP 5349 | 0.0.0.0/0 | TURN over TLS (optional) |
| UDP 49160-49200 | 0.0.0.0/0 | relay ports (`min-port`/`max-port`) |
| TCP 22 | your IP only | SSH (or none, with SSM Session Manager) |

Never open: coturn's CLI (5766), port 3000. Require IMDSv2 on the instance.

## Build (on your PC)

A static binary, so it runs on any Linux x86_64 regardless of its libc:

```sh
rustup target add x86_64-unknown-linux-musl
# ring builds C code: it needs a musl C compiler (Arch: pacman -S musl; Debian: musl-tools)
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release -p signaling-server --target x86_64-unknown-linux-musl
file target/x86_64-unknown-linux-musl/release/signaling-server   # "statically linked"
```

## Order of operation

1. **Before anything else:** AWS Budgets, a zero-spend budget and a monthly cost budget with
   e-mail alerts.
2. In the console: the instance, an Elastic IP associated with it, the security group above,
   IMDSv2 required.
3. On the instance, as root:
   ```sh
   useradd --system --no-create-home --shell /usr/sbin/nologin screensharing
   install -d -m 0755 /etc/screensharing /var/lib/screensharing/acme
   install -d -m 0750 -g screensharing /etc/screensharing/tls
   install -d -m 0700 /etc/credstore
   # The secrets: generated here, never copied anywhere else except to the streamer
   (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-room-secret)
   (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-turn-secret)
   ```
   The room secret also goes to the streamer (`SCREENSHARING_ROOM_SECRET_FILE` on your PC, in
   a 0600 file). The TURN secret stays on the instance.
4. Copy the binary to `/usr/local/bin/signaling-server`, the scripts and the units (table
   above); fill in `signaling.env` and the coturn template.
5. coturn: `apt install coturn`, check `systemctl cat coturn` against the drop-in, then
   `systemctl daemon-reload && systemctl enable --now coturn`.
6. First certificate (certbot >= 5.4, from the distribution or snap), before the signaling
   server holds port 80:
   ```sh
   certbot certonly --staging --preferred-profile shortlived --standalone \
     --ip-address ELASTIC_IP --deploy-hook /usr/local/lib/screensharing/certbot-deploy-hook.sh
   ```
   If it works, the same without `--staging`.
7. `systemctl enable --now signaling-server`. From now on port 80 belongs to it, so renewals use
   the webroot:
   ```sh
   certbot reconfigure --cert-name ELASTIC_IP --webroot \
     --webroot-path /var/lib/screensharing/acme \
     --deploy-hook /usr/local/lib/screensharing/certbot-deploy-hook.sh
   certbot renew --dry-run
   ```
   IP certificates last 160 hours. Make sure certbot renews well before the end: in
   `/etc/letsencrypt/renewal/ELASTIC_IP.conf` set `renew_before_expiry = 4 days`, so a
   renewal happens about every 2.7 days and the alert (below 3 days) means one was missed.
8. `systemctl enable --now cert-expiry-check.timer traffic-cutoff.timer`.
9. Test from a phone on mobile data, then watch the first month's bill.

## TURN credentials: what coturn 4.18 does (measured)

Tested on coturn 4.18.0 (Docker) with credentials from the signaling server and a minimal TURN
client:

- An expired credential cannot create a new allocation ("time-limited username timestamp is
  in the past").
- An allocation created before the credential expired is **not** dropped when it expires:
  refreshes, new permissions and data keep working, even after the nonce goes stale and
  coturn asks to re-authenticate (438): it accepts the expired credential again. An
  allocation can therefore live on indefinitely while its client refreshes it.
- Refreshing an allocation with a different, valid credential fails with 441 (Wrong
  Credentials): a session's credential cannot be swapped.

So the 6-hour validity limits how long a credential can **start** allocations, not how long
they last. Any viewer page receives a credential, so whoever copies one can keep a relay open.

**Decision: accept the limits rather than restart coturn every day.** A daily restart would
drop legitimate sessions too. What bounds the cost instead: `max-bps` (8 Mbit/s per session),
`bps-capacity` (24 Mbit/s in total), `user-quota`/`total-quota`, `denied-peer-ip` (no private
targets), and the 90 GB monthly traffic cutoff. Revisit if the traffic graphs show relaying
that no room explains.

## If something fails

- **Renewal:** `cert-expiry-check.service` fails and logs a warning with under 3 days left.
  `systemctl --failed` shows it; add `OnFailure=` to forward it to a notifier of your choice.
- **Traffic:** at 90 GB sent in the month (AWS gives 100 GB free) `traffic-cutoff` stops
  coturn. Relayed viewers then fail; direct ones keep working. Start coturn again by hand next
  month.
- **Secrets:** to change one, write the new file in `/etc/credstore` and restart the service
  (credentials are read at start); a new room secret also goes to the streamer.

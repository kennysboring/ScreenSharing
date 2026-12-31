# Deploy: signaling server and coturn on one machine

One machine (here an EC2 instance: sa-east-1, `t3.micro`, Debian 13 or Ubuntu 24.04, amd64; the
same steps work on any Linux VPS) runs the signaling server (HTTPS on 443, the ACME challenge on
80) and coturn (TURN relay). The streamer stays on your PC; viewers open
`https://<SERVER_NAME>/room/<id>`, where SERVER_NAME is the domain (or, on the IP-certificate
path, the Elastic IP). Steps marked **(AWS)** are the only ones that depend on AWS.

Nothing here creates AWS resources: do that in the console, in the order below. No file here
holds a secret; secrets are generated on the instance and live only in `/etc/credstore`.

[RUNBOOK.md](RUNBOOK.md) has the same setup as blocks to paste, as it was done on EC2 in two
stages: the web server first, coturn later. This file has the reasons and the measurements.

## Files

| File | Goes to |
|---|---|
| `systemd/signaling-server.service` | `/etc/systemd/system/` |
| `systemd/signaling.env.example` | `/etc/screensharing/signaling.env` (fill in SERVER_NAME) |
| `systemd/cert-expiry-check.{service,timer}` | `/etc/systemd/system/` |
| `systemd/traffic-cutoff.{service,timer}` | `/etc/systemd/system/` (set `TRAFFIC_IFACE`) |
| `systemd/resolved-screensharing.conf` | `/etc/systemd/resolved.conf.d/screensharing.conf` |
| `coturn/turnserver.conf.template` | `/etc/coturn/turnserver.conf.template` (fill in the IPs) |
| `coturn/coturn-screensharing.conf` | `/etc/systemd/system/coturn.service.d/screensharing.conf` |
| `coturn/relay.nft` | `/etc/screensharing/relay.nft` |
| `scripts/*.sh` | `/usr/local/lib/screensharing/` (mode 0755, owner root); `deploy-b.sh` is run from where it was sent |
| `tests/*.sh` | nowhere: they test the scripts on any machine, without touching it |

## Network

Inbound rules, the same in the AWS security group and in a VPS firewall:

| Port | Source | For | Open at |
|---|---|---|---|
| TCP 443 | 0.0.0.0/0 | viewer page, POST and DELETE /rooms, WebSockets (TLS) | step 2 |
| TCP 80 | 0.0.0.0/0 | only the ACME http-01 challenge | step 2 |
| TCP 22 | your IP only | SSH (or none, with SSM Session Manager or SSH over a VPN) | step 2 |
| UDP 3478 | 0.0.0.0/0 | STUN / TURN | step 10, after coturn is verified |
| TCP 5349 | 0.0.0.0/0 | TURN over TLS | step 10, after coturn is verified |
| UDP 49160-49200 | 0.0.0.0/0 | relay ports (`min-port`/`max-port`) | step 10, after coturn is verified |

coturn's ports open only once coturn runs with this configuration and passed the local checks
of step 10: with the package's default configuration coturn accepts any user (its sample
configuration: "by default no credentials mechanism is used") and has no `denied-peer-ip`, so
it would relay into private addresses, the metadata service's included.

Never open: TCP 3478 (coturn listens there, but no client is told to use it: the TURN URLs
are UDP 3478 and TLS 5349; add `turn:SERVER_NAME:3478?transport=tcp` to
`SCREENSHARING_TURN_URLS` first if you ever want it), UDP 5349 (DTLS, not offered), TCP
49160-49200 (`no-tcp-relay`), coturn's CLI (5766), port 3000. **(AWS)** Require IMDSv2 on the
instance.

**Firewall on the machine (nftables).** **(AWS)** Optional: the security group already does
it. **VPS: required**, unless the provider has a firewall in front of the machine with the same
rules. `/etc/nftables.conf`, with YOUR_IP filled in:

```
#!/usr/sbin/nft -f
flush ruleset
table inet filter {
    chain input {
        type filter hook input priority filter; policy drop;
        ct state established,related accept
        ct state invalid drop
        iif lo accept
        meta l4proto { icmp, ipv6-icmp } accept
        tcp dport { 80, 443 } accept
        ip saddr YOUR_IP tcp dport 22 accept
        # coturn: uncomment at step 10
        # udp dport { 3478, 49160-49200 } accept
        # tcp dport 5349 accept
    }
}
```

Check it with `nft -c -f /etc/nftables.conf`, apply it with `nft -f /etc/nftables.conf` while a
second SSH session stays open (so a mistake does not lock you out), then
`systemctl enable nftables`.

These rules do not protect the machine from its own relay: what coturn relays to the machine's
own private address (see "TURN: what coturn does") is local traffic, which comes in through
`lo` and is taken by `iif lo accept`. Neither does the security group, which it never crosses.
Only binding the machine's other UDP services to loopback does (step 10).

## Build (on your PC)

A static binary, so it runs on any Linux x86_64 regardless of its libc:

```sh
rustup target add x86_64-unknown-linux-musl
# ring builds C code: it needs a musl C compiler (Arch: pacman -S musl; Debian: musl-tools)
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release -p signaling-server --target x86_64-unknown-linux-musl
file target/x86_64-unknown-linux-musl/release/signaling-server   # "static-pie linked"
```

## Certificate

### certbot

**Domain path: the distribution's package is enough.** Debian 13 has certbot 4.0.0 and
Ubuntu 24.04 has 2.9.0; both have `--deploy-hook`, `--dry-run`, `--webroot-path` and
`certbot reconfigure` (certbot >= 2.3), and ship `certbot.timer`, which runs `certbot -q renew`
twice a day (their cron entry stands aside under systemd):

```sh
apt install certbot
systemctl list-timers certbot.timer
```

**IP path: certbot from snap**, since neither package has `--ip-address` (certbot >= 5.4
needed; Ubuntu's 2.9.0 has no `--preferred-profile` either). Install only one certbot: two would
mean two renewal timers.

```sh
apt install snapd && snap install core      # Debian; Ubuntu already has snapd
snap install --classic certbot
ln -s /snap/bin/certbot /usr/local/bin/certbot
certbot --version
systemctl list-timers snap.certbot.renew.timer   # the snap's renewal timer, twice a day
```

Either timer's `certbot renew` renews what is due and runs the deploy hook stored with each
certificate.

### By domain (the main path)

A name you control, with an A record `SERVER_NAME -> ELASTIC_IP` and a TTL of 300 s, so moving
to another machine (a VPS) is a DNS change. Let's Encrypt's usual certificate: 90 days,
renewed by certbot 30 days before the end; `cert-expiry-check` warns 14 days before
(`CERT_WARN_DAYS=14`, the unit's default).

```sh
# Test against the staging server: saves nothing, runs no hook
certbot certonly --dry-run --standalone -d SERVER_NAME
# Then the real one
certbot certonly --standalone -d SERVER_NAME \
  --deploy-hook /usr/local/lib/screensharing/certbot-deploy-hook.sh
```

### By IP (a fragile alternative)

Without a domain, Let's Encrypt issues for the Elastic IP itself (shortlived profile). It is
fragile:

- it lasts about 6.7 days (160 hours), so certbot renews every ~2.7 days and a failed renewal
  leaves 4 days at most to notice and fix it;
- no IP certificate was ever issued with this setup;
- that Safari on iOS and Chrome on Android accept it, for the page and for `turns:`, was not
  checked;
- the address in every link, in the streamer's command and in the certificate changes with the
  machine.

Needs certbot >= 5.4, from snap (above). SERVER_NAME is then the Elastic IP:

```sh
certbot certonly --dry-run --preferred-profile shortlived --standalone --ip-address ELASTIC_IP
certbot certonly --preferred-profile shortlived --standalone --ip-address ELASTIC_IP \
  --deploy-hook /usr/local/lib/screensharing/certbot-deploy-hook.sh
```

In `/etc/letsencrypt/renewal/ELASTIC_IP.conf` set `renew_before_expiry = 4 days` (after the
`certbot reconfigure` of step 8, which rewrites that file), and make the alert match:
`systemctl edit cert-expiry-check.service` with `[Service]` `Environment=CERT_WARN_DAYS=3`.

## Order of operation

1. **(AWS) Before anything else:** AWS Budgets, a zero-spend budget and a monthly cost budget
   with e-mail alerts.
2. **(AWS)** In the console: the instance, an Elastic IP associated with it, IMDSv2 required,
   and a security group with only the step-2 rules of the table (443, 80, 22). On a VPS: the
   same rules in its firewall. Domain path: the A record (TTL 300).
3. On the machine, in a root shell (`sudo -i`), as every step below that runs there:
   ```sh
   useradd --system --no-create-home --shell /usr/sbin/nologin screensharing
   install -d -m 0755 /etc/screensharing /var/lib/screensharing/acme /usr/local/lib/screensharing
   install -d -m 0750 -g screensharing /etc/screensharing/tls
   install -d -m 0700 /etc/credstore
   # The secrets: generated here, never copied anywhere else except to the streamer
   (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-room-secret)
   (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-turn-secret)
   ```
   The room secret also goes to the streamer (`SCREENSHARING_ROOM_SECRET_FILE` on your PC, in
   a 0600 file). The TURN secret stays on the machine.
4. coturn, masked **before** it is installed: the Debian and Ubuntu packages enable and start
   it at install, with their default configuration. A mask made by hand survives the install
   (the package only removes masks it made itself).
   ```sh
   systemctl mask coturn
   apt install coturn nftables   # nftables only for its command: its service stays off
   turnserver --version          # 4.6.1 on Debian 13 and Ubuntu 24.04
   ```
5. Copy the binary to `/usr/local/bin/signaling-server`, the scripts, the units and the coturn
   drop-in (table above). Fill in `signaling.env` (SERVER_NAME) and the coturn template (the
   IPs; on a VPS whose interface has the public address, `listening-ip` is that address and the
   `external-ip` line goes), installed now that coturn's group exists:
   `install -o root -g turnserver -m 0640 turnserver.conf.template /etc/coturn/`. Set
   `TRAFFIC_IFACE` (`ip -br link`). Compare `systemctl cat coturn` with the drop-in, then
   `systemctl daemon-reload`.

   Before coturn ever starts, turn off LLMNR and mDNS: on Debian 13's AWS image systemd-resolved
   listens for LLMNR on 0.0.0.0:5355, which relayed clients can reach (step 10). On a machine
   without systemd-resolved, skip the restart.
   ```sh
   install -D -m 0644 resolved-screensharing.conf /etc/systemd/resolved.conf.d/screensharing.conf
   systemctl restart systemd-resolved
   ```
6. certbot (above): the distribution's package for a domain, the snap for an IP.
7. The first certificate, by domain or by IP (above), while port 80 is still free. No service
   runs yet: the deploy hook only copies the files, to `/etc/screensharing/tls` and
   `/etc/coturn/tls`.
8. The signaling server, then renewals through its webroot (port 80 is now its):
   ```sh
   systemctl enable --now signaling-server
   certbot reconfigure --cert-name SERVER_NAME --webroot \
     --webroot-path /var/lib/screensharing/acme
   certbot renew --dry-run
   ```
   `reconfigure` first makes a dry run (staging server) with the new settings, and saves them
   only if it succeeds: on a failure the certificate stays on standalone, whose renewals would
   fail with port 80 taken. Check that `/etc/letsencrypt/renewal/SERVER_NAME.conf` says
   `authenticator = webroot`. The deploy hook of step 7 stays; giving `--deploy-hook` again
   would only make certbot ask whether to run it in the dry run.
9. coturn, last, with the certificate already in place, and the traffic cutoff before it:
   ```sh
   systemctl enable --now traffic-cutoff.timer
   systemctl unmask coturn
   systemctl enable --now coturn
   ```
   RUNBOOK.md, 2.3, also tests that the cutoff stops coturn.
10. Check coturn on the machine before opening its ports:
    ```sh
    /usr/local/lib/screensharing/coturn-check.sh SERVER_NAME    # ends with "coturn-check: OK"
    ```
    It exits 1 at the first of these that fails:
    - coturn and `traffic-cutoff.timer` are running;
    - coturn listens on PRIVATE_IP only: TCP 3478 and 5349, UDP 3478 (it also opens UDP 5349,
      DTLS, which stays closed in the firewall), and nothing listens on the CLI's 5766;
    - no other UDP socket listens outside loopback, but the DHCP client's (port 68). coturn lets
      relayed clients reach the machine's own private address (see "TURN: what coturn does"), so
      anything listening there would be reachable through the relay: stop it or bind it to
      loopback;
    - the running configuration has `no-cli` and `relay-threads=1`, mode 0600 and owner turnserver;
    - the relay's firewall table is loaded, and its traffic is being counted;
    - the certificate on TCP 5349 is valid for SERVER_NAME;
    - a TURN client is refused (403) for peers in five of the `denied-peer-ip` ranges, and
      accepted for the machine's own address.

    It ends by restarting coturn, which drops active relays. Run it again after installing
    anything else on the machine.

    Then open UDP 3478, TCP 5349 and UDP 49160-49200 (security group, or the commented
    nftables lines), and from outside: `turnutils_stunclient SERVER_NAME` answers, and
    `openssl s_client -connect SERVER_NAME:5349 -verify_hostname SERVER_NAME
    -verify_return_error </dev/null` (`-verify_ip` on the IP path) ends with
    `Verify return code: 0 (ok)`.
11. `systemctl enable --now cert-expiry-check.timer`.
12. Test from a phone on mobile data, then watch the first month's bill.

## TLS reload: what coturn and the hook do (measured)

Measured in Docker on coturn 4.18.0 and on Debian 13's package, 4.6.1 (Ubuntu 24.04 packages
the same version; its build was not run), with test certificates:

- SIGUSR2 ("Reloading TLS certificates and keys") swaps the certificate of a TLS listener that
  is up, and a TURN-over-TLS session open across it went on with no loss.
- A coturn started without the certificate files has no TLS listener ("tls-listening-port 5349
  is configured, but the TLS and DTLS listeners are disabled" on 4.18.0); SIGUSR2 after the
  files appear does **not** open it; a restart does.
- Given a certificate that does not match the key, SIGUSR2 keeps the current certificate
  ("invalid private key" in the log) and coturn goes on.
- The packaged unit has no ExecReload; the drop-in adds `ExecReload=/bin/kill -USR2 $MAINPID`.

So the deploy hook reloads both services when they run (`systemctl try-reload-or-restart`,
which does nothing to a stopped one, so the first issue works with nothing running; a stopped
or masked coturn is left alone). For a running coturn it first looks for its TLS port: if
nothing listens there, coturn started without the files, and the hook restarts it, which
**drops every active relay**. That only happens after such a broken start; ordinary renewals
do not touch sessions. A service whose copy failed is neither reloaded nor restarted, and the
hook exits 1.

## TURN: what coturn does (measured)

Measured in Docker without network, with this template (test addresses, logs on stdout instead
of syslog), a minimal TURN client and credentials computed as the signaling server computes
them.

**Measured on 4.6.1 (Debian 13's package) and on 4.18.0, with the same results:**

- **Peers** (CreatePermission): 403 for 169.254.169.254, both ends of 10/8 and of 172.16/12,
  192.168/16, both ends of 100.64/10, 127/8, 0/8 and multicast; allowed just outside 10/8 and
  172.16/12 and for a public address. With `allow-loopback-peers` added, 127/8 is still 403
  except an address allowed by name: `denied-peer-ip` covers it on its own. IPv6 peers get 443
  (Peer Address Family Mismatch): the relay is IPv4 only, so the IPv6 `denied-peer-ip` lines
  are never reached.
- **Except the machine's own private address:** coturn allows it as a peer ("Whitelisting
  external-ip private part" at start, from `external-ip=ELASTIC_IP/PRIVATE_IP`), while its
  neighbours stay 403. A relayed client can send UDP to whatever listens on that address or on
  0.0.0.0; the check of step 10 fails if anything else does.
- **`max-bps`** limits each allocation **in each direction**: offered 2 MB/s, one delivered
  1.07 MB/s (1.9 MB/s with no limit); on 4.6.1, offered 2 MB/s both ways at once, 1.00 MB/s to
  the client and 1.02 MB/s to the peer. What goes over it is dropped.
- **`bps-capacity`, left out of the template, is an admission limit:** each allocation reserves
  `max-bps` from it, whatever it sends. With 3000000 / 1000000, 3 allocations at once on the
  whole server: the 4th got "486 Allocation Bandwidth Quota Reached".
- **Quotas:** the 9th allocation of one username and the 41st in all get "486 Allocation Quota
  Reached". On 4.6.1, 5 viewers with 6 allocations each were all accepted.
- **Credentials refused** (401, no allocation): none, a wrong password, one expired a minute
  ago, a username without `:`, with a non-numeric or with an empty timestamp. 4.18.0 logs the
  reason ("have expired", "are wrong", "Cannot find credentials"); 4.6.1 logged only two
  "Cannot find credentials" lines for the six refusals.
- **An expired credential keeps its allocation alive:** made with a credential valid for 4 s,
  the allocation still took a Refresh and a new permission after it expired. With
  `stale-nonce=3`, coturn asked for a new nonce (438) and accepted the expired credential
  again.

**Measured only on 4.6.1: does the pacer's traffic fit in `max-bps`?** Bursts as `send_pacer.rs`
makes them at a 4 Mbit/s target, the default until 2026-12-29 (an IDR of 100 KB at 3x, 12 Mbit/s,
then 1.3x, 5.2 Mbit/s, without a pause), in 1200-byte packets, for 15 to 20 s:

| Traffic | Mean | Lost, `max-bps=1000000` | Lost, `max-bps=1500000` |
|---|---|---|---|
| IDR every 4 s, 1 s or 0.5 s + 5.2 Mbit/s | 5.3 to 6.3 Mbit/s | 0 | 0 |
| IDR of 150 KB every 1 s + 6.5 Mbit/s | 7.2 Mbit/s | 0 | 0 |
| IDR every 1 s + 7.2 Mbit/s | 7.6 Mbit/s | 0.9% | 0 |
| IDR every 1 s + 7.8 Mbit/s | 8.2 Mbit/s | 7.6% | 0 |
| IDR every 1 s + 9.1 Mbit/s | 9.4 Mbit/s | 18.6% | 0 |

At the default 6 Mbit/s target (2026-12-29; an IDR at 18 Mbit/s, then at most 7.8), 24 s each:

| Traffic | Mean | Lost, `max-bps=1000000` | Lost, `max-bps=1500000` |
|---|---|---|---|
| A game as measured: 4.1 Mbit/s, 2 s at 6.9 in every 8, IDR of 107 KB every 4 s | 4.1 Mbit/s | 0 | 0 |
| The whole target, IDR of 150 KB every 4 s | 6.3 Mbit/s | 0 | 0 |
| 0.9 of the target, IDR of 107 KB every 1 s | 6.1 Mbit/s | 0 | 0 |
| The pacer full, IDR of 107 KB every 4 s | 7.9 Mbit/s | 0.8% | 0 |
| The pacer full, IDR of 107 KB every 1 s | 8.3 Mbit/s | 3.6% | 0 |

The IDRs alone lose nothing: at 18 Mbit/s one lasts ~50 ms, and coturn counts by the second. What
goes over 8 Mbit/s is a picture that keeps the pacer full for seconds, and resends come on top. So
the template has 1500000. With `--bitrate` over about 8 Mbit/s, raise it again (1.4 times the
bitrate), and the worst case below with it.

**Measured only on 4.18.0** (an earlier test): refreshing an allocation with a different, valid
credential fails with 441 (Wrong Credentials): a session's credential cannot be swapped.

So a credential's 2 minutes limit how long it can **start** allocations, not how long they last. Any
viewer page receives one, with each offer, so whoever copies one can keep a relay open: what ends it is
the quota of its transmission, or the transmission's end ("The relay's quotas").

**Decision: accept the limits rather than restart coturn every day.** A daily restart would
drop legitimate sessions too. What bounds the traffic instead: `max-bps` (12 Mbit/s per
allocation and direction), `total-quota` (40 allocations; `user-quota`, 8 per username),
`denied-peer-ip` (no private targets but the machine's own address), and the 90 GB monthly
traffic cutoff. Since deploy B the quotas come before all of these.

**Decision: no `bps-capacity`,** since it refused viewers instead of slowing them. The price is
a higher worst case: 40 x 12 Mbit/s = **480 Mbit/s, about 216 GB/h**, with every allocation full
in one direction, as video is. `max-bps` counts each direction apart, so a client that fills
both reaches twice that (960 Mbit/s, 432 GB/h). At 216 GB/h the 90 GB last 25 minutes:
the cutoff, not coturn, is what bounds the month's bill.

The cutoff checks every 15 s (`AccuracySec=1s`), so the month can go over the 90 GB by what leaves
in one interval: **0.9 GB at 480 Mbit/s, 1.8 GB at 960**. That stays under the 95 GB of the second
limit, which leaves the 5 GB in between to the signaling server alone.

**Why 40 and not more: the relay has 41 ports,** 49160-49200, and each allocation takes one.
Measured on 4.6.1 with this template, clients on UDP and TLS: 40 accepted, on 40 different ports,
and the 41st refused (486); freed, the same again. With `total-quota=80` only 41 fit, and the rest
get 508: the ports, not the quota, are the limit then. At the 2 allocations a browser opens, 40 are
**20 browsers**. The streamer opens none since deploy B.

**How many viewers fit: the 5 a room admits, in 4 full rooms.** A browser gets a new username with each
call and is expected to open 2 allocations (one per TURN URL) on a single network; `user-quota` stops one
username at 8. Allocations left by a browser that vanished hold their place until they expire (10
minutes by default).

## Limits

The signaling server counts by the address of the TCP connection, and reads no header for it
(`X-Forwarded-For` and the like say whatever the client wants). An IPv6 client counts by its /64. A
refusal costs the client nothing, so whoever keeps trying gets in as soon as there is a place, and
what one address uses up is never taken from another's: only the limits "in all" are shared.

| At once | Default | Variable (`SCREENSHARING_...`) |
|---|---|---|
| Connections of an address | 30 | `MAX_CONNECTIONS_PER_IP` |
| Connections in all | 1000 | `MAX_CONNECTIONS` |
| Rooms of an address | 3 | `MAX_ROOMS_PER_IP` |
| Rooms in all | 30 | `MAX_ROOMS` |
| Viewers of a room | 5 | `MAX_VIEWERS_PER_ROOM` |
| Viewers of an address, in every room | 15 | `MAX_VIEWERS_PER_IP` |

| So many at once, then in a time | Default | Variable |
|---|---|---|
| Rooms made by an address | `5:20/h` | `RATE_ROOMS` |
| Viewers let into a room, from everywhere | `20:20/m` | `RATE_JOINS_PER_ROOM` |
| Viewers let into a room, from one address | `10:10/m` | `RATE_JOINS` |
| Viewers back in a room, from one address | `30:30/m` | `RATE_RETURNS` |
| New connections of an address | `120:120/m` | `RATE_CONNECTIONS` |
| Requests of an address | `120:120/m` | `RATE_REQUESTS` |
| Viewer pages of an address (19 KB; 65 uncompressed, counted as 3) | `30:30/m` | `RATE_PAGES` |
| Messages of a host's WebSocket, 4 KB each | `300:20/s` | `RATE_HOST_MESSAGES` |
| Messages of a viewer's | `60:5/s` | `RATE_VIEWER_MESSAGES` |

They go in `/etc/screensharing/signaling.env`, and a restart applies them. A value that cannot be
read keeps the server from starting, and the journal says which.

What they answer: a connection too many is closed before TLS; requests and pages get 429; a room gets
503, which the streamer shows as a full server; a viewer gets 503, and its page tries again. Messages
over the rate are not refused: that WebSocket is read more slowly.

**Coming back is not coming in.** A viewer whose network went away without a word takes its own place
when it returns, even in a full room and before the server noticed: it says which call it had, which
only it and the host know. Those returns have a rate of their own.

## The relay's quotas

What goes through coturn costs the machine's monthly 100 GB; what goes directly costs nothing, and none
of this touches it: without a relay to give, the page still gets coturn's STUN, which tells it its public
address where no other server can.

| In GB of 10^9 bytes, days and months in UTC | Default | Variable (`SCREENSHARING_RELAY_...`) |
|---|---|---|
| A transmission | 4 | `GB_PER_ROOM` |
| A day of an address that transmits (IPv6: its /64) | 6 | `GB_PER_IP` |
| A day in all | 9 | `GB_PER_DAY` |
| The month, by the whole machine: no new relay from there on, the open ones go on | 75 | `GB_PER_MONTH` |

The first three end the relays that are open. The month's is the larger of the traffic cutoff's own count
and the relay's. They are counted in `/var/lib/screensharing/signaling/relay`, over restarts of either
service: a room that the same address makes in the 10 minutes after the server starts goes on with the
count of the one it had. `admin free NUMBER` takes a room out of the quotas until it closes: what it
relays leaves the others' alone, but counts in the month, and the cutoff at 90 GB stops it like any other.

**Who relays.** Only the viewer gets a TURN credential, new with each offer and good for 2 minutes. The
streamer needs none: the viewer's relay reaches it where STUN found it. That stops connecting, where it did
before, when the viewer needs the relay **and** the streamer's network lets no UDP out to ports 49160-49200, or
answers STUN with nothing, or leaves by another public address for the relay than for the STUN server.

**How it is counted** (coturn 4.6.1 as in Debian 13; another version has to be measured again). coturn's
verbose log says what each session has sent every 4096 packets, some 2.5 MB of video, 3 s at 6 Mbit/s, and
when it ends. `coturn-start.sh` hands that log to `signaling-server relay-meter`, inside coturn's own
service: it listens nowhere, writes the totals in `/run/screensharing-relay`, and lets only errors reach
the journal, without addresses. A stranger can put lines in that log, through the username: coturn's own
begin with a key made at each start. Headers count, 28 bytes a packet. If coturn is killed, up to 4096
packets of each session are not counted.

**How it ends.** The pages are told and hang up, a few seconds and MB after the quota. For one that does
not, `relay-stop.sh`, every 15 s after the traffic cutoff, puts its port in the firewall: up to some 20 s
in all, 1.5 MB/s at most in each direction. The same script restarts a coturn that nobody counts, and with
no count for 20 s nobody gets a relay.

**Below port 1024 the relay sends nothing** (`relay.nft`): a table of its own, about what coturn's user
sends from ports 49160-49200, loaded by coturn's service at each start, so after a reboot too. If your
firewall's rules begin with `flush ruleset`, loading them takes this table away until the next 15 s.

**The record**, for abuse: `/var/lib/screensharing/signaling/record/`, a file for each UTC day, that only
root and the service's user can read. Rooms made and ended, with the address and the bytes relayed; the
addresses of who came in and what each relayed; quotas over and rooms freed. Never a link, a room's id, a
credential or anything of the calls. Each file goes 30 days after its day, by the timer above even with the
server stopped, and all of it takes 100 MB at most (`SCREENSHARING_RECORD_MAX_MB`): a day that fills
its part says so and stops there.

## The admin command

`signaling-server admin` (RUNBOOK, A.4) reaches the running server through
`/run/screensharing/admin.sock`, never the network. Its directory is closed to all but root and the
service's user, and the server asks the kernel who is calling and answers root alone. A room goes by
a number, which a restart changes; neither its link nor its id is ever shown. `admin usage` shows the
relay's day and month, and `admin free NUMBER` takes a room out of its quotas.

A closed room is remembered (a hash of its id) for as long as a room can live, so its viewers are
told that it is over and the streamer is answered 410 instead of 404: on a 404 it would make another
room by itself. The blocks and those hashes are in `/var/lib/screensharing/signaling/blocks`; if
that file cannot be read, the server starts without blocks, sets it aside as `blocks.broken` and says
so in the journal.

What it cannot do: the video goes straight from the streamer to its viewers, or through coturn. The
pages end it and so does the streamer's program, but altered ones would not.

## If something fails

- **Renewal:** `cert-expiry-check.service` checks both copies (the signaling server's and
  coturn's) and fails when one ends within `CERT_WARN_DAYS` or is missing. The warning goes
  **only** to the journal (`journalctl -t cert-expiry`) and the failed unit to
  `systemctl --failed`: nothing is sent anywhere, so look, or add `OnFailure=` to forward it
  to a notifier of your choice. certbot's own errors, the hook's included, are in
  `/var/log/letsencrypt/letsencrypt.log`.
- **The deploy hook, after a renewal that worked:** certbot does not run it again. It logs the
  hook's failure, counts the renewal as done, and calls the hook only at the next one (about 60
  days later for a domain certificate). Until then the services keep the previous certificate,
  and `cert-expiry-check` warns only when that one is close to its end. Fix the cause and run
  the hook by hand, as root:
  ```sh
  RENEWED_LINEAGE=/etc/letsencrypt/live/SERVER_NAME \
    /usr/local/lib/screensharing/certbot-deploy-hook.sh; echo "exit $?"
  ```
  `exit 0` means both copies were replaced and the running services told to reload. It is safe
  to repeat.
- **Traffic:** at 90 GB sent in the month (AWS gives 100 GB free) `traffic-cutoff` stops
  coturn: relayed viewers then fail, direct ones keep working. At 95 GB it stops the signaling
  server too: nobody transmits or comes in, and who already watches directly goes on. Both start
  again by themselves when the month turns (UTC), or within 15 s of a higher limit in
  `traffic-cutoff.service`. What it did is in the journal (`journalctl -t traffic-cutoff`). It only
  starts what it stopped: to keep coturn off, `systemctl disable --now coturn`.
- **Relay without a count:** `admin usage` says so, and nobody gets a relay until coturn runs with its
  meter again, by itself in some 75 s (`journalctl -t relay-stop`). If the relay's count itself cannot be
  read, the server starts from zero and sets it aside as `relay.broken`.
- **Secrets:** to change one, write the new file in `/etc/credstore` and restart the service
  (credentials are read at start); a new room secret also goes to the streamer.

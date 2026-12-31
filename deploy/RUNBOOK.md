# Runbook: the two stages, as executed

How this deploy was set up on EC2 (sa-east-1, `t3.micro`, Debian 13, amd64) in December 2026, in
the order it was run: stage 1 is the web server alone, stage 2 adds coturn. The reasons and the
measurements are in the [README](README.md).

`SERVER_NAME` stands for the domain. Five things differ from what was typed on the day:

- The LLMNR fix (`resolved-screensharing.conf`) is in step 2.2. It was found at step 2.5 and
  applied by hand, after coturn had started but with its ports still closed.
- Step 2.5 is now `coturn-check.sh`. It was a pasted block that only listed the other UDP
  sockets.
- Step 1.9 keeps a room secret that already exists.
- Step 1.9 stops at the first error. It was a plain list of commands.
- The blocks' messages are in English. They were in Portuguese.

**Every server block needs a root shell.** Run `sudo -i` first, on its own, and paste the block
once the root prompt shows; pasted together, the block may not reach the new shell. Without root
the blocks fail.

The blocks in parentheses stop at the first error; go on only when the last line is
`BLOCK ... OK`. Where a block starts with `D=SERVER_NAME`, change only that line. The stage-2
blocks can be repeated and keep existing secrets. Step 1.9 is for a new machine: repeated after
stage 2, it turns TURN off.

## Stage 1: the web server, without coturn

1. **AWS console:** a zero-spend budget and a monthly one, with e-mail alerts. Region sa-east-1.
2. **PC:** an SSH key with a passphrase:
   `ssh-keygen -t ed25519 -f ~/.ssh/screensharing -C screensharing`
3. **AWS console:** EC2, Key Pairs, Import: only `~/.ssh/screensharing.pub`.
4. **AWS console:** a security group with inbound TCP 22 from "My IP", TCP 80 and TCP 443 from
   0.0.0.0/0, and nothing else.
5. **AWS console:** the instance: Debian 13, 64-bit (x86), `t3.micro`, that key and security
   group, no automatic public IP. Advanced details: Metadata version "V2 only", Credit
   specification "Standard" (T3 defaults to Unlimited).
6. **AWS console:** an Elastic IP, associated with the instance.
7. **registro.br:** DNS in advanced mode, an A record for the name with the Elastic IP, no AAAA.
   registro.br documents up to 1 hour for a change to show, and up to 3 to switch modes.

### 1.8 PC: copy the files

Once `dig` shows the Elastic IP. The binary: README, "Build".

```sh
dig +short SERVER_NAME @1.1.1.1
ssh -i ~/.ssh/screensharing admin@SERVER_NAME mkdir -p screensharing
scp -i ~/.ssh/screensharing target/x86_64-unknown-linux-musl/release/signaling-server \
  deploy/scripts/*.sh deploy/systemd/* admin@SERVER_NAME:screensharing/
ssh -i ~/.ssh/screensharing admin@SERVER_NAME
```

### 1.9 Server: install, with TURN commented out

```sh
(
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get -y upgrade
apt-get -y install certbot openssl
cd /home/admin/screensharing
id screensharing >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin screensharing
install -d -m 0755 /etc/screensharing /var/lib/screensharing/acme /usr/local/lib/screensharing
install -d -m 0750 -g screensharing /etc/screensharing/tls
install -d -m 0700 /etc/credstore
[ -s /etc/credstore/screensharing-room-secret ] ||
  (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-room-secret)
install -m 0755 signaling-server /usr/local/bin/
install -m 0755 certbot-deploy-hook.sh cert-expiry-check.sh /usr/local/lib/screensharing/
install -m 0644 signaling-server.service cert-expiry-check.service cert-expiry-check.timer /etc/systemd/system/
install -m 0644 signaling.env.example /etc/screensharing/signaling.env
# No TURN in this stage: the server refuses to start with the URLs and no secret
sed -i '/^SCREENSHARING_TURN_URLS=/s/^/#/' /etc/screensharing/signaling.env
sed -i '/turn-secret/s/^/#/' /etc/systemd/system/signaling-server.service
sed -i 's# /etc/coturn/tls/fullchain.pem$##' /etc/systemd/system/cert-expiry-check.service
systemctl daemon-reload
echo "BLOCK 1.9 OK"
)
```

### 1.10 Server: the certificate

The second command only if the dry run passed.

```sh
certbot certonly --dry-run --standalone -d SERVER_NAME
certbot certonly --standalone -d SERVER_NAME \
  --deploy-hook /usr/local/lib/screensharing/certbot-deploy-hook.sh
```

On the day, the first real request failed with "No such authorization", a passing error at Let's
Encrypt: the same command, repeated minutes later with nothing changed, worked.

### 1.11 Server: start, and renew through the webroot

```sh
systemctl enable --now signaling-server cert-expiry-check.timer
systemctl status signaling-server --no-pager
certbot reconfigure --cert-name SERVER_NAME --webroot \
  --webroot-path /var/lib/screensharing/acme
certbot renew --dry-run
systemctl start cert-expiry-check.service && systemctl --failed
```

### 1.12 PC: the room secret, and the test

`curl` prints 200. Then open the room link on a phone, on Wi-Fi first; on mobile data the direct
connection may fail, which is what stage 2 is for.

```sh
mkdir -p ~/.config/screensharing
(umask 077; ssh -i ~/.ssh/screensharing admin@SERVER_NAME \
  sudo cat /etc/credstore/screensharing-room-secret > ~/.config/screensharing/room-secret-stream)
curl -sS -o /dev/null -w '%{http_code}\n' https://SERVER_NAME/health
SCREENSHARING_ROOM_SECRET_FILE=~/.config/screensharing/room-secret-stream \
  target/release/streamer-client https://SERVER_NAME --source file
```

## Stage 2: coturn

With nobody watching: steps 2.3 to 2.5 restart services.

### 2.1 PC: copy the files

```sh
ssh -i ~/.ssh/screensharing admin@SERVER_NAME mkdir -p screensharing
scp -i ~/.ssh/screensharing deploy/scripts/*.sh deploy/systemd/* deploy/coturn/* \
  admin@SERVER_NAME:screensharing/
ssh -i ~/.ssh/screensharing admin@SERVER_NAME
```

### 2.2 Server: install and configure coturn, still masked

apt complaining that `coturn.service is masked` is expected. The deploy hook, run by hand, copies
the certificate of stage 1; it issues nothing.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
cd /home/admin/screensharing
export DEBIAN_FRONTEND=noninteractive
state=$(dpkg-query -W -f='${db:Status-Status}' coturn 2>/dev/null || true)
[ "$state" = installed ] || systemctl mask coturn
apt-get update
apt-get -y install coturn curl

# LLMNR and mDNS off, before coturn ever runs: the relay reaches what listens on this machine
install -D -m 0644 resolved-screensharing.conf /etc/systemd/resolved.conf.d/screensharing.conf
if systemctl is-active --quiet systemd-resolved; then systemctl restart systemd-resolved; fi

# The TURN secret: only if there is none
[ -s /etc/credstore/screensharing-turn-secret ] ||
  (umask 077; openssl rand -base64 33 | tr -d '\n' > /etc/credstore/screensharing-turn-secret)

# Both IPs come from the instance itself (IMDSv2)
T=$(curl -fsS -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token)
meta() { curl -fsS -H "X-aws-ec2-metadata-token: $T" "http://169.254.169.254/latest/meta-data/$1"; }
PRIV=$(meta local-ipv4)
PUB=$(meta public-ipv4)
[ "$(getent ahostsv4 $D | awk 'NR==1 {print $1}')" = "$PUB" ] || { echo "ERROR: the DNS does not point here"; exit 1; }

install -d -m 0755 /etc/coturn
sed "s/ELASTIC_IP/$PUB/g; s/PRIVATE_IP/$PRIV/g" turnserver.conf.template > /run/turnserver.template
install -o root -g turnserver -m 0640 /run/turnserver.template /etc/coturn/turnserver.conf.template
rm /run/turnserver.template
install -D -m 0644 coturn-screensharing.conf /etc/systemd/system/coturn.service.d/screensharing.conf
install -m 0755 coturn-config.sh coturn-check.sh certbot-deploy-hook.sh traffic-cutoff.sh /usr/local/lib/screensharing/
systemctl daemon-reload

# The certificate that already exists
RENEWED_LINEAGE=/etc/letsencrypt/live/$D /usr/local/lib/screensharing/certbot-deploy-hook.sh
cmp /etc/letsencrypt/live/$D/fullchain.pem /etc/coturn/tls/fullchain.pem
cmp /etc/letsencrypt/live/$D/privkey.pem /etc/coturn/tls/privkey.pem
echo "BLOCK 2.2 OK"
)
```

### 2.3 Server: the traffic cutoff, tested on coturn

With a limit of 0 GB the cutoff must stop coturn; then the limit goes back to 90 GB. The month's
count starts here: what was sent earlier in the month is not in it.

```sh
(
set -euo pipefail
cd /home/admin/screensharing
IFACE=$(ip -o -4 route show default | awk 'NR==1 {print $5}')
[ -e "/sys/class/net/$IFACE/statistics/tx_bytes" ]
sed "s/^Environment=TRAFFIC_IFACE=.*/Environment=TRAFFIC_IFACE=$IFACE/" traffic-cutoff.service > /etc/systemd/system/traffic-cutoff.service
install -m 0644 traffic-cutoff.timer /etc/systemd/system/
systemctl daemon-reload
# Repeated runs would hit systemd's start limit
clear_limits() { systemctl reset-failed coturn.service traffic-cutoff.service traffic-cutoff.timer 2>/dev/null || true; }
cutoff() { clear_limits; systemctl start traffic-cutoff.service; }
cutoff
systemctl enable traffic-cutoff.timer

systemctl unmask coturn
systemctl enable coturn
clear_limits
systemctl restart coturn
systemctl is-active coturn

# The test: a limit of 0 GB
X=/run/systemd/system/traffic-cutoff.service.d
restore() { rm -rf $X; systemctl daemon-reload; clear_limits; systemctl restart traffic-cutoff.timer; }
trap restore EXIT
systemctl stop traffic-cutoff.timer
mkdir -p $X
printf '[Service]\nEnvironment=TRAFFIC_LIMIT_GB=0\n' > $X/test.conf   # not the signaling server's limit
systemctl daemon-reload
cutoff
[ "$(systemctl is-active coturn || true)" = inactive ] || { echo "ERROR: the cutoff did not stop coturn"; exit 1; }

# Back to 90 GB: coturn must stay up
restore
systemctl start coturn
cutoff
systemctl is-active coturn traffic-cutoff.timer
systemctl show traffic-cutoff.service -p Environment | grep 'TRAFFIC_LIMIT_GB=90'
echo "BLOCK 2.3 OK"
)
```

### 2.4 Server: turn TURN on in the signaling server

Restarts the signaling server: open rooms are lost.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
E=/etc/screensharing/signaling.env
U=/etc/systemd/system
# Touch the signaling server only with coturn already up
systemctl is-active coturn
[ -s /etc/credstore/screensharing-turn-secret ]
sed -i -E "s/^#+(SCREENSHARING_TURN_URLS=)/\1/; /^SCREENSHARING_TURN_URLS=/s/SERVER_NAME/$D/g" $E
sed -i -E 's/^#+(LoadCredential=turn-secret:|Environment=SCREENSHARING_TURN_SECRET_FILE=)/\1/' $U/signaling-server.service
sed -i '/^ExecStart=/{/coturn/!s#$# /etc/coturn/tls/fullchain.pem#}' $U/cert-expiry-check.service
grep "^SCREENSHARING_TURN_URLS=turn:$D:3478?transport=udp,turns:$D:5349?transport=tcp\$" $E
grep '^LoadCredential=turn-secret:' $U/signaling-server.service
grep '^Environment=SCREENSHARING_TURN_SECRET_FILE=' $U/signaling-server.service
grep '^ExecStart=.*/etc/screensharing/tls/fullchain.pem /etc/coturn/tls/fullchain.pem$' $U/cert-expiry-check.service
systemctl daemon-reload
systemctl restart signaling-server
sleep 2
curl -fsS -o /dev/null -w 'health %{http_code}\n' --resolve $D:443:127.0.0.1 https://$D/health
systemctl start cert-expiry-check.service
echo "BLOCK 2.4 OK"
)
```

### 2.5 Server: check coturn, ports still closed

Must end with `coturn-check: OK`. Do not open the ports otherwise.

```sh
/usr/local/lib/screensharing/coturn-check.sh SERVER_NAME
```

### 2.6 AWS console: open coturn's ports

Three inbound rules, each from 0.0.0.0/0: UDP 3478, TCP 5349, UDP 49160-49200. Not TCP 3478 nor
UDP 5349: coturn listens there, but no client is told to use them.

### 2.7 The final test

PC (`Verify return code: 0 (ok)`, then the file video):

```sh
openssl s_client -connect SERVER_NAME:5349 \
  -verify_hostname SERVER_NAME -verify_return_error </dev/null 2>/dev/null | grep 'Verify return'
SCREENSHARING_ROOM_SECRET_FILE=~/.config/screensharing/room-secret-stream \
  target/release/streamer-client https://SERVER_NAME --source file
```

Server, what the machine sends (Ctrl+C to leave):

```sh
F=/sys/class/net/$(ip -o -4 route show default | awk 'NR==1 {print $5}')/statistics/tx_bytes
while sleep 5; do a=${b:-$(<$F)}; b=$(<$F); echo "sending: $(( (b-a)*8/5000 )) kbit/s"; done
```

Phone, on mobile data: the room link ending in `#relay,stats`, then in `#relay-tls,stats`
(reload the page after changing it). The `path:` line shows `local relay (udp)` and
`local relay (tls)`; the rate above rises with the video and falls when the page closes. Both
worked on 2026-12-24. For a proof, `systemctl stop coturn` must stop the `#relay` video.

### Turning it off

Server, coturn only; it stays off across reboots, and direct viewers go on:

```sh
systemctl disable --now coturn; systemctl mask coturn; systemctl is-active coturn
```

Then remove the three rules of 2.6 in the AWS console (not instead: connections already open may
outlive the rules). Back to stage 1, on the server:

```sh
(
set -euo pipefail
sed -i -E 's/^(SCREENSHARING_TURN_URLS=)/#\1/' /etc/screensharing/signaling.env
sed -i -E 's/^(LoadCredential=turn-secret:|Environment=SCREENSHARING_TURN_SECRET_FILE=)/#\1/' /etc/systemd/system/signaling-server.service
sed -i 's# /etc/coturn/tls/fullchain.pem$##' /etc/systemd/system/cert-expiry-check.service
systemctl daemon-reload
systemctl restart signaling-server
sleep 2
systemctl is-active signaling-server
echo "BLOCK OFF OK"
)
```

Without SSH, or to stop everything: "Stop instance" in the AWS console (the Elastic IP stays
associated, and billed). To turn coturn on again: 2.3, 2.4, 2.5, then 2.6.

## Updating

The signaling server first, then the streamer: an older page does not know what a newer streamer
may send. Only the binary changes here; if `deploy/` changed too, its files go as in 1.8 and 2.1.

**With nobody watching.** The restart loses the open rooms: the streamer exits, the picture stops
for everyone, and their pages stay on "connecting...". The old link does not come back: start the
streamer again and send the new one. coturn is not touched.

### U.1 PC: build and check

In the repository, with everything committed.

```sh
(
set -euo pipefail
[ -z "$(git status --porcelain)" ] || { echo "ERROR: uncommitted changes"; exit 1; }
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release -p signaling-server --target x86_64-unknown-linux-musl
cd target/x86_64-unknown-linux-musl/release
file signaling-server | grep -E 'statically linked|static-pie linked'
sha256sum signaling-server | tee signaling-server.sha256
echo "BLOCK U.1 OK"
)
```

### U.2 PC: send

Under another name: nothing is replaced yet. The last command checks the copy on the server.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
cd target/x86_64-unknown-linux-musl/release
ssh -i ~/.ssh/screensharing admin@$D mkdir -p screensharing/update
scp -i ~/.ssh/screensharing signaling-server signaling-server.sha256 "admin@${D}:screensharing/update/"
ssh -i ~/.ssh/screensharing admin@$D 'cd screensharing/update && sha256sum -c signaling-server.sha256'
echo "BLOCK U.2 OK"
)
```

### U.3 Server: swap and restart

`ssh -i ~/.ssh/screensharing admin@SERVER_NAME`, then `sudo -i`. The version that was running stays
in `signaling-server.previous`. If the new one does not answer, the block puts that one back by
itself and ends with an error.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
BIN=/usr/local/bin/signaling-server
OLD=/usr/local/lib/screensharing/signaling-server.previous
cd /home/admin/screensharing/update
sha256sum -c signaling-server.sha256
if cmp -s signaling-server $BIN; then echo "Already installed: nothing to do"; exit 0; fi
healthy() {
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    sleep 1
    systemctl is-active --quiet signaling-server &&
      curl -fsS -o /dev/null --max-time 5 --resolve $D:443:127.0.0.1 https://$D/health 2>/dev/null &&
      return 0
  done
  return 1
}
install -m 0755 $BIN $OLD
install -m 0755 signaling-server $BIN.new
mv -f $BIN.new $BIN
systemctl restart signaling-server || true
if ! healthy; then
  journalctl -u signaling-server -n 20 --no-pager || true
  install -m 0755 $OLD $BIN.new
  mv -f $BIN.new $BIN
  systemctl reset-failed signaling-server || true
  systemctl restart signaling-server
  if healthy; then echo "ERROR: the new version did not answer; the previous one is back"
  else echo "ERROR: neither version answers"; fi
  exit 1
fi
systemctl is-active signaling-server
sha256sum $BIN $OLD
echo "BLOCK U.3 OK"
)
```

### U.4 PC: the new page is up

Compares the page served with the repository's. The room in the address does not have to exist.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
curl -fsS -o /dev/null -w 'health %{http_code}\n' https://$D/health
curl -fsS https://$D/room/check | cmp - crates/signaling-server/static/index.html
echo "BLOCK U.4 OK"
)
```

### U.5 Server: back to the previous version

Only if needed, as root. It restarts the server too: the same warning.

```sh
(
set -euo pipefail
BIN=/usr/local/bin/signaling-server
OLD=/usr/local/lib/screensharing/signaling-server.previous
[ -s $OLD ]
install -m 0755 $OLD $BIN.new
mv -f $BIN.new $BIN
systemctl reset-failed signaling-server || true
systemctl restart signaling-server
sleep 2
systemctl is-active signaling-server
cmp $OLD $BIN
echo "BLOCK U.5 OK"
)
```

### U.6 PC: the streamer

Not while streaming. The backup is named after the date of the build it keeps, outside `target`,
which `cargo clean` empties.

```sh
(
set -euo pipefail
B=~/.local/share/screensharing
F=target/release/streamer-client
mkdir -p $B
if [ -e $F ]; then
  K=$B/streamer-client-$(date -r $F +%Y%m%d-%H%M%S)
  [ -e $K ] || cp -p $F $K
  cmp $F $K
  echo "backup: $K"
fi
# Before the =: optional, the server of who has no server.conf, or none in it. It stays in the program,
# where anybody who has it can read it, and in no file of the repository
SCREENSHARING_BUILD_SERVER= \
  cargo build --release -p streamer-client --features screen,audio
ls -l $F
echo "BLOCK U.6 OK"
)
```

To go back, copy the backup over `target/release/streamer-client`.

To give the program an address, put it after the `=`: `SCREENSHARING_BUILD_SERVER=https://SERVER_NAME`. The
`server = ` line of `~/.config/screensharing/server.conf` always wins, so whoever has one goes on as
before, and anybody can point the program at another server. A `server.conf` without `secret_file` is a server
without a password.

### U.7 PC: stream the screen with sound

```sh
SCREENSHARING_ROOM_SECRET_FILE=~/.config/screensharing/room-secret-stream \
  target/release/streamer-client https://SERVER_NAME --source screen --audio
```

It asks for the mode (`--mode game`, `balanced` or `watch` skips the question), then for the screen.

For games, `balanced` (900p) on a good network and `game` (720p) on a weak one. The rate goes up to
6 Mbit/s in every mode; `--bitrate 4M` lowers that, also for a network that stalls in the first
seconds.

The sound is that of every program playing on this PC, with these exceptions:

- **Never in**, whatever is chosen: Discord and its other clients, programs that play or record
  other programs' sound (equalizers, loopbacks, recorders), and any that has not said yet who it is.
- **Out until turned on**: apps for calls (Zoom, Teams, Telegram...), programs that cannot be told
  from others, and a browser while it uses the microphone.

The panel, http://127.0.0.1:8787 on this PC, lists the programs playing, says why one is out, and
turns each on or off at once. "Keep in calls" is a browser's own choice: to stay in while it uses
the microphone. The choices are kept for the next time in
`~/.config/screensharing/audio-programs.json`, except those of a program that cannot be told from
others: they last until it closes.

None of these options is needed; each can be repeated, with a program's name or binary:

- `--audio-exclude PROGRAM`: out;
- `--audio-allow PROGRAM`: in, if it is an app for calls or was turned off before;
- `--audio-allow-mic BROWSER`: in, even while it uses the microphone.

What counts, first to last: what is never in, a switch in the panel, `--audio-exclude`, the two
`--audio-allow`, the choices kept, the default.

**Discord open in a browser** is only noticed while the browser uses the microphone. Without it (just
listening, for one) it is a browser like any other, and the voices of the call go into the stream:
turn the browser off in the panel.

### U.8 Server: the relay's limit for 6 Mbit/s

Once, for streamers with the 6 Mbit/s default: `max-bps` from 8 to 12 Mbit/s per allocation (what was
measured, and the new worst case, are in the README). With nobody watching: coturn restarts, and that
drops the viewers on the relay. The signaling server and the direct viewers are not touched.

`ssh -i ~/.ssh/screensharing admin@SERVER_NAME`, then `sudo -i`. If coturn does not come back with
the new limit, the block puts the old one back and ends with an error.

```sh
(
set -euo pipefail
T=/etc/coturn/turnserver.conf.template
R=/run/coturn-screensharing/turnserver.conf
K=/etc/coturn/turnserver.conf.template.8mbit
# Stopped by hand or by the traffic cutoff: not started here
systemctl is-active --quiet coturn || { echo "ERROR: coturn is not running; nothing changed"; exit 1; }
if grep -qx 'max-bps=1500000' $T && grep -qx 'max-bps=1500000' $R; then echo "Already done"; exit 0; fi
[ "$(grep -c '^max-bps=1000000$' $T)" = 1 ] || { echo "ERROR: unexpected max-bps; nothing changed"; exit 1; }
healthy() {
  sleep 3
  systemctl is-active --quiet coturn && grep -qx "max-bps=$1" $R
}
cp -p $T $K
sed -i 's/^max-bps=1000000$/max-bps=1500000/' $T
systemctl restart coturn || true
if ! healthy 1500000; then
  cp -p $K $T
  systemctl reset-failed coturn || true
  systemctl restart coturn || true
  if healthy 1000000; then echo "ERROR: coturn did not take it; the old limit is back"
  else echo "ERROR: coturn is not running"; fi
  exit 1
fi
stat -c '%U:%G %a' $T
grep '^max-bps=' $R
echo "BLOCK U.8 OK"
)
```

`stat` must say `root:turnserver 640`. Then watch with `#relay` in the link, as in 2.7. To go back:
`cp -p /etc/coturn/turnserver.conf.template.8mbit /etc/coturn/turnserver.conf.template`, then
`systemctl restart coturn`.

## Deploy A: limits, the admin command and the faster cutoff

Once, over the version before. It replaces the signaling server, its unit, and the traffic cutoff
(script, service and timer); coturn, the secrets and `signaling.env` are not touched, and the room
secret is still required. What each limit is, and how to change it, is in the README, "Limits".

**With nobody watching**: it restarts the signaling server, as U.3 does. The streamer in use goes on
working, without an update.

First U.1, on the PC.

### A.1 PC: send

Into a directory of its own: nothing is replaced yet.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cp target/x86_64-unknown-linux-musl/release/signaling-server "$T/"
cp deploy/systemd/signaling-server.service deploy/systemd/traffic-cutoff.{service,timer} "$T/"
cp deploy/scripts/traffic-cutoff.sh "$T/"
(cd "$T" && sha256sum -- * > SHA256SUMS)
ssh -i ~/.ssh/screensharing admin@$D mkdir -p screensharing/deploy-a
scp -i ~/.ssh/screensharing "$T"/* "admin@${D}:screensharing/deploy-a/"
ssh -i ~/.ssh/screensharing admin@$D 'cd screensharing/deploy-a && sha256sum -c SHA256SUMS'
echo "BLOCK A.1 OK"
)
```

### A.2 Server: install, check, and back by itself if something fails

`ssh -i ~/.ssh/screensharing admin@SERVER_NAME`, then `sudo -i`. What was there is kept in
`/usr/local/lib/screensharing/before-a`. At the first check that fails, or if the connection drops,
the block puts it all back and ends with an error.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
NEW=/home/admin/screensharing/deploy-a
LIB=/usr/local/lib/screensharing
OLD=$LIB/before-a
BIN=/usr/local/bin/signaling-server
UNITS=/etc/systemd/system
FILES="signaling-server signaling-server.service traffic-cutoff.service traffic-cutoff.timer traffic-cutoff.sh"
place() {
  case $1 in
  signaling-server) echo $BIN ;;
  *.sh) echo $LIB/$1 ;;
  *) echo $UNITS/$1 ;;
  esac
}
die() { echo "ERROR: $1"; exit 1; }
[ "$(id -u)" = 0 ] || die "run as root (sudo -i)"
cd $NEW
sha256sum -c --quiet SHA256SUMS
if cmp -s signaling-server $BIN; then echo "Already installed: nothing to do"; exit 0; fi

# What this machine is like
systemctl is-active --quiet signaling-server || die "the signaling server is not running; nothing changed"
systemctl is-active --quiet traffic-cutoff.timer || die "traffic-cutoff.timer is not running; nothing changed"
grep -q '^LoadCredential=turn-secret:' $UNITS/signaling-server.service || die "TURN is off here; nothing changed"
IFACE=$(sed -n 's/^Environment=TRAFFIC_IFACE=//p' $UNITS/traffic-cutoff.service)
[ -n "$IFACE" ] && [ -e "/sys/class/net/$IFACE/statistics/tx_bytes" ] || die "no TRAFFIC_IFACE; nothing changed"
COTURN=$(systemctl is-active coturn || true)
sent() { cut -d' ' -f2 "/var/lib/screensharing/traffic/$(date -u +%Y-%m)"; }
SENT=$(sent)

healthy() {
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    sleep 1
    systemctl is-active --quiet signaling-server &&
      curl -fsS -o /dev/null --max-time 5 --resolve $D:443:127.0.0.1 https://$D/health 2>/dev/null &&
      return 0
  done
  return 1
}
back() {
  trap '' HUP INT TERM
  echo "putting the previous version back"
  journalctl -u signaling-server -u traffic-cutoff -n 20 --no-pager || true
  systemctl stop traffic-cutoff.timer || true
  for F in $FILES; do cp -p $OLD/$F "$(place $F).new" && mv -f "$(place $F).new" "$(place $F)"; done
  systemctl daemon-reload
  systemctl reset-failed signaling-server traffic-cutoff.service 2>/dev/null || true
  systemctl restart signaling-server || true
  systemctl start traffic-cutoff.timer || true
  if healthy; then echo "ERROR: the new version was refused; the previous one is back"
  else echo "ERROR: neither version answers"; fi
}

rm -rf $OLD
install -d -m 0700 $OLD
for F in $FILES; do cp -p "$(place $F)" $OLD/; done
trap 'exit 1' HUP INT TERM
trap back EXIT

systemctl stop traffic-cutoff.timer
for F in $FILES; do
  case $F in signaling-server | *.sh) M=0755 ;; *) M=0644 ;; esac
  install -o root -g root -m $M $F "$(place $F).new"
  [ $F != traffic-cutoff.service ] || sed -i "s/^Environment=TRAFFIC_IFACE=.*/Environment=TRAFFIC_IFACE=$IFACE/" "$(place $F).new"
  mv -f "$(place $F).new" "$(place $F)"
done
systemctl daemon-reload
systemctl restart signaling-server
healthy || die "the new version does not answer"

# The page, compressed
curl -fsS --compressed -D - -o /dev/null --resolve $D:443:127.0.0.1 https://$D/room/check |
  grep -i '^content-encoding: gzip' || die "the page is not compressed"
# The orders: from root, and from nobody else
$BIN admin rooms || die "the admin command"
if runuser -u nobody -- $BIN admin rooms 2>/dev/null; then die "the admin command obeys anybody"; fi
[ "$(stat -c '%U %a' /run/screensharing /run/screensharing/admin.sock | tr '\n' ' ')" = "screensharing 700 screensharing 600 " ] || die "who can reach the socket"
# A block that outlives a restart (192.0.2.1 is nobody's address)
SAID=$($BIN admin block 192.0.2.1 --for 5m --reason test) || die "the admin command: block"
[[ $SAID != *WARNING* ]] || die "$SAID"
systemctl restart signaling-server
healthy || die "no answer after a restart"
$BIN admin unblock 192.0.2.1 || die "the block was not kept"
# The cutoff: the month's count goes on, and nothing it should not touch stopped
systemctl start traffic-cutoff.service || die "the traffic cutoff"
systemctl restart traffic-cutoff.timer
systemctl is-active --quiet traffic-cutoff.timer || die "the cutoff's timer"
[ "$(sent)" -ge "$SENT" ] || die "the month's traffic count was lost"
[ "$(systemctl is-active coturn || true)" = "$COTURN" ] || die "coturn changed"
systemctl is-active --quiet signaling-server || die "the signaling server stopped"

trap - EXIT
rm -f $LIB/signaling-server.previous
install -m 0755 $OLD/signaling-server $LIB/signaling-server.previous
echo "sent this month: $(($(sent) / 1000000)) MB; coturn: $COTURN"
[ "$COTURN" = active ] || echo "NOTE: coturn was already stopped, and does not come back by itself: systemctl start coturn"
echo "BLOCK A.2 OK"
)
```

### A.3 PC: check from outside

U.4, unchanged. Then stream as always (U.7), with one viewer on mobile data and one on Wi-Fi.

### A.4 Server: the admin command, on a room of yours

As root, while you stream to a page of your own:

```sh
signaling-server admin rooms            # its number, how long, how many watch, and your address
signaling-server admin close NUMBER
```

The page says "A transmissão terminou" at once. The streamer of before this deploy does not know the
message: its panel says the server is away, it does not make another room, and it stops by itself 10
minutes later; "Parar" ends it at once. The rest of the command, any time:

```sh
signaling-server admin block ADDRESS --for 7d --reason "why"   # closes its rooms, puts it out of others'
signaling-server admin blocks
signaling-server admin unblock ADDRESS
```

An address may be a whole neighbourhood's (carriers put many clients behind one): prefer short
blocks. One that is blocked cannot open the page either.

### A.5 Server: back to before deploy A

Only if needed, as root, with nobody watching. The blocks are kept, but that version does not read
them.

```sh
(
set -euo pipefail
LIB=/usr/local/lib/screensharing
OLD=$LIB/before-a
UNITS=/etc/systemd/system
[ -s $OLD/signaling-server ] || { echo "ERROR: nothing kept in $OLD"; exit 1; }
systemctl stop traffic-cutoff.timer
install -m 0755 $OLD/signaling-server /usr/local/bin/signaling-server.new
mv -f /usr/local/bin/signaling-server.new /usr/local/bin/signaling-server
install -m 0755 $OLD/traffic-cutoff.sh $LIB/
install -m 0644 $OLD/signaling-server.service $OLD/traffic-cutoff.{service,timer} $UNITS/
systemctl daemon-reload
systemctl reset-failed signaling-server || true
systemctl restart signaling-server
systemctl start traffic-cutoff.timer
sleep 2
systemctl is-active signaling-server traffic-cutoff.timer
echo "BLOCK A.5 OK"
)
```

## Deploy B: the relay's credentials, quotas and record

Once, over deploy A. The relay is the viewer's alone, does not reach ports below 1024, and is counted:
so much for a transmission, an address and a day. It replaces the signaling server and its unit, adds to
coturn's configuration and service, and adds a step to the traffic cutoff's; the 90 and 95 GB stay. It
installs the package `nftables` if it is not there, and leaves that one's own service off. No port is
opened. What each part does, and how to change it, is in the README, "The relay's quotas".

**With nobody watching**: it restarts the signaling server and coturn. The streamer in use goes on
working, without an update.

First U.1, on the PC.

### B.1 PC: send

Into a directory of its own: nothing is replaced yet.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cp target/x86_64-unknown-linux-musl/release/signaling-server "$T/"
cp deploy/systemd/signaling-server.service deploy/systemd/traffic-cutoff.service "$T/"
cp deploy/coturn/{coturn-screensharing.conf,turnserver.conf.template,relay.nft} "$T/"
cp deploy/scripts/{coturn-config,coturn-check,coturn-start,relay-stop,deploy-b}.sh "$T/"
(cd "$T" && sha256sum -- * > SHA256SUMS)
ssh -i ~/.ssh/screensharing admin@$D mkdir -p screensharing/deploy-b
scp -i ~/.ssh/screensharing "$T"/* "admin@${D}:screensharing/deploy-b/"
ssh -i ~/.ssh/screensharing admin@$D 'cd screensharing/deploy-b && sha256sum -c SHA256SUMS'
echo "BLOCK B.1 OK"
)
```

### B.2 Server: install, check, and back by itself if something fails

`ssh -i ~/.ssh/screensharing admin@SERVER_NAME`, then one command, which takes about half a minute:

```sh
sudo bash screensharing/deploy-b/deploy-b.sh SERVER_NAME
```

It ends with `DEPLOY B OK`. At the first check that fails, or if the connection drops, it puts back
what was there, kept in `/usr/local/lib/screensharing/before-b`, and ends with an `ERROR` that says
why; if the connection dropped, `sudo journalctl -t deploy-b` says how it ended. Run again after it
worked, it changes nothing.

### B.3 Check

On the PC, U.4, unchanged. Then on the server, the renewal of the certificate, which the new firewall
rules must not touch (this one saves nothing):

```sh
sudo certbot renew --dry-run
```

Then stream as always (U.7) to a page of your own with `#relay` at the end of the link, some 2 minutes,
and see it counted, a few seconds late:

```sh
sudo signaling-server admin usage
sudo signaling-server admin rooms
```

The RELAY column goes up by some 45 MB a minute at 6 Mbit/s. A second page, without `#relay`, on the same
network, leaves it as it is. Last, a viewer on mobile data: whether it needs the relay now is in its
`#stats` ("path").

### B.4 Server: a room without quotas, and the record

```sh
sudo signaling-server admin rooms          # its number
sudo signaling-server admin free NUMBER    # no relay quota until it closes; the 90 GB still count
sudo ls /var/lib/screensharing/signaling/record
sudo cat /var/lib/screensharing/signaling/record/YYYY-MM-DD.log
```

### B.5 Server: back to before deploy B

Only if needed, with nobody watching. **It deletes the 30-day record**, whose old days the version
before would never remove: copy it first if you need it. The count of the relay is kept.

```sh
sudo bash screensharing/deploy-b/deploy-b.sh SERVER_NAME back
```

It ends with `DEPLOY B UNDONE`.

## Deploy C: the relay's connections, the versions and the open mode

Once, over deploy B. It replaces the signaling server, and in coturn's configuration the line `user-quota`,
which goes from 8 to 3; units, scripts, firewall, quotas and the 90 and 95 GB stay. No port is opened and no
package installed. **The open mode stays off:** a room still takes the secret, and the streamer in use goes
on working without an update. What each part does is in the README, "The relay's connections" and "The
open mode".

**With nobody watching**: it restarts the signaling server and coturn.

First U.1, on the PC.

### C.1 PC: send

Into a directory of its own: nothing is replaced yet.

```sh
(
set -euo pipefail
D=SERVER_NAME
[[ $D == *.* ]] || { echo "ERROR: put the domain in D="; exit 1; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
cp target/x86_64-unknown-linux-musl/release/signaling-server deploy/scripts/deploy-c.sh "$T/"
(cd "$T" && sha256sum -- * > SHA256SUMS)
ssh -i ~/.ssh/screensharing admin@$D mkdir -p screensharing/deploy-c
scp -i ~/.ssh/screensharing "$T"/* "admin@${D}:screensharing/deploy-c/"
ssh -i ~/.ssh/screensharing admin@$D 'cd screensharing/deploy-c && sha256sum -c SHA256SUMS'
echo "BLOCK C.1 OK"
)
```

### C.2 Server: install, check, and back by itself if something fails

`ssh -i ~/.ssh/screensharing admin@SERVER_NAME`, then one command, which takes about half a minute:

```sh
sudo bash screensharing/deploy-c/deploy-c.sh SERVER_NAME
```

It ends with `DEPLOY C OK`. If something it needs is not there, it says what, with `nothing changed`: it
only asks for what the two services use. At the first check that fails after that, or if the connection
drops, it puts back what was there, kept in `/usr/local/lib/screensharing/before-c`, and ends with an
`ERROR` that says why; if the connection dropped, `sudo journalctl -t deploy-c` says how it ended (nothing
there: it had not begun to change, or it finished). Run again after it worked, it changes nothing.

### C.3 Check

On the PC, U.4, unchanged. Then stream with the program in use now (U.7), to a page of your own with `#relay`
at the end of the link, and on the server:

```sh
sudo signaling-server admin usage
```

`connections` says 3 open with Chrome (2 with Firefox) after a few seconds, and 0 some seconds after the page
is closed. Then close the room with the new program (U.6): the panel must say that the administrator ended
the transmission, and not try again.

```sh
sudo signaling-server admin rooms          # its number
sudo signaling-server admin close NUMBER
```

### C.4 Server: the new settings

Nothing to do now. They are in `/etc/screensharing/signaling.env`, take a `sudo systemctl restart
signaling-server`, and are off without a line there: `SCREENSHARING_OPEN` and `SCREENSHARING_MIN_VERSION`.
Set the second only when everybody has the new program: it refuses all the ones from before 0.2.0.

### C.5 Server: back to before deploy C

Only if needed, with nobody watching. The count of the relay, the record and the blocks are kept. The version
before knows no open mode: with it a room always takes the secret, whatever `signaling.env` says.

```sh
sudo bash screensharing/deploy-c/deploy-c.sh SERVER_NAME back
```

It ends with `DEPLOY C UNDONE`. The new program works with that version too.

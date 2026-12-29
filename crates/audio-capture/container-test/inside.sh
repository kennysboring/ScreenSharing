#!/bin/bash
# Runs in the container (see run.sh): each scenario leaves its recording and the probe's output.
cd /work
# pipewire-pulse's clients want the folder to be their user's
mkdir -m 700 /run/pw/user
export XDG_RUNTIME_DIR=/run/pw/user PIPEWIRE_DEBUG=0
mkdir -p "$HOME/.config/pipewire/pipewire.conf.d"
# An output and a microphone that need no hardware
cat >"$HOME/.config/pipewire/pipewire.conf.d/fake.conf" <<'CONF'
context.objects = [
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = speakers
      media.class = Audio/Sink audio.position = [ FL FR ] monitor.channel-volumes = true
      priority.session = 1000 } }
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = othersink
      media.class = Audio/Sink audio.position = [ FL FR ] priority.session = 500 } }
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = microphone
      media.class = Audio/Source/Virtual audio.position = [ FL FR ] } }
]
CONF

daemon() {
    pipewire >>pipewire.log 2>&1 & pw=$!
    for _ in $(seq 50); do pw-cli info 0 >/dev/null 2>&1 && break; sleep 0.1; done
    wireplumber >>wireplumber.log 2>&1 & wp=$!
    pipewire-pulse >>pulse.log 2>&1 & pulse=$!
    sleep 2
}

tones=()
tone() { ./tone "$@" >>tone.log 2>&1 & last=$!; tones+=("$last"); }
# Through the PulseAudio server, as Discord's clients do
pulse_tone() { # NAME BINARY FREQ
    pacat --client-name="$1" --property=application.process.binary="$2" --format=float32le \
        --rate=48000 --channels=2 "tone$3.raw" >>tone.log 2>&1 & last=$!; tones+=("$last")
}
stop() { kill "$@" 2>/dev/null; wait "$@" 2>/dev/null; }
quiet() { [ ${#tones[@]} -eq 0 ] || stop "${tones[@]}"; tones=(); sleep 0.5; }
probe() { # NAME SECONDS [OPTIONS...]
    local name=$1 seconds=$2; shift 2
    ./audio-probe --out "/work/$name.wav" --seconds "$seconds" "$@" >"$name.txt" 2>&1 & probe=$!
}
snapshot() { pw-dump >"$1.json"; }

mix() {
    tone mpv mpv 440
    tone Music musicplayer 700
    tone Discord Discord 3000
    pulse_tone vesktop vesktop 3400
    tone Chromium electron37 2300
    tone Firefox firefox 1900
    pulse_tone Song player 1100
    sleep 1.5
    snapshot mix-before
    pw-record -P '{ stream.capture.sink = true }' --target speakers --format f32 --rate 48000 mix-heard.wav >/dev/null 2>&1 & heard=$!
    sleep 1.5
    probe mix 5
    sleep 2.5
    snapshot mix-during
    wait $probe
    sleep 0.5
    stop $heard
    snapshot mix-after
}
# The same tone as the fake Discord's, from a program that may be captured: the check must see it
control() { tone mpv mpv 440; tone Other other 3000; sleep 1; probe control 3; wait $probe; }
reopen() {
    tone Discord Discord 3000
    tone Music musicplayer 700
    sleep 1; probe reopen 9; sleep 1.5
    tone mpv mpv 440; sleep 2; stop $last; sleep 2; tone mpv mpv 440
    wait $probe
}
late() {
    tone Music musicplayer 700
    sleep 1; probe late 7; sleep 1
    tone Discord Discord 3000 late 1500
    tone mpv mpv 440 late 3000
    wait $probe
}
# The news comes 35 ms after the sound: without the hold it leaks from 25 ms on, with it at 50
becomes() {
    export LEAD=${LEAD:-35}
    tone Music musicplayer 700
    sleep 1; probe becomes 40; sleep 1
    for _ in $(seq 25); do
        tone Game game 440 becomes 700 Discord 3000
        sleep 1.4; stop $last
    done
    wait $probe
}
mic() {
    tone Music musicplayer 700
    tone Firefox firefox 440
    # Allowed by name, which is not to be kept in a call
    sleep 1; probe mic 9 --audio-allow firefox; sleep 2.5
    # The same browser records, and the call's voices come from another stream of its own
    tone Firefox firefox 3000 mic; sleep 2.5; stop $last
    wait $probe
}
# Everything opens and closes at once: PipeWire gives the ids of one to the other
churn() {
    tone Music musicplayer 700
    sleep 1; probe churn 20; sleep 0.5
    for _ in $(seq 60); do
        tone mpv mpv 440; a=$last; sleep 0.0$((RANDOM % 90 + 10))
        kill $a 2>/dev/null; tone Discord Discord 3000; b=$last
        sleep 0.1$((RANDOM % 90 + 10)); kill $b 2>/dev/null
    done
    wait $probe
}
# Someone links the fake Discord into the capture by hand
intruder() {
    tone Music musicplayer 700
    sleep 0.5
    pw-link -oI tone >intruder-music.txt
    tone Discord Discord 3000
    sleep 1
    local port input
    probe intruder 8; sleep 2
    for _ in $(seq 5); do
        for port in $(pw-link -oI tone | awk '{print $1}'); do
            for input in $(pw-link -iI screensharing-audio | awk '{print $1}'); do
                pw-link "$port" "$input" 2>/dev/null && echo "$port" >>intruder-links.txt
            done
        done
        sleep 0.8
    done
    wait $probe
}
# The fake Discord is linked in by hand and PipeWire refuses to let the capture remove the link,
# until it is allowed to 3 s later. The capture is stopped meanwhile: it must not be faster
stuck() {
    tone Music musicplayer 700
    tone Discord Discord 3000
    sleep 1; probe stuck 10; sleep 2.5
    local client port link links
    client=$(pw-dump | python3 graph.py client)
    kill -STOP $probe
    for port in $(pw-dump | python3 graph.py discord-ports); do
        pw-link "$port" "$(pw-dump | python3 graph.py own-port)"
    done
    links=$(pw-dump | python3 graph.py discord-links)
    for link in $links; do pw-cli permissions "$client" "$link" 0400; done
    kill -CONT $probe
    sleep 3
    pw-dump | python3 graph.py discord-links >stuck-during.txt
    for link in $links; do pw-cli permissions "$client" "$link" 0710; done
    sleep 1
    pw-dump | python3 graph.py discord-links >stuck-after.txt
    wait $probe
}
# Every Wine program has the same binary, its loader
wine() {
    tone deadlock.exe wine64-preloader 440
    tone Chromium steamwebhelper 2300
    sleep 1; probe wine 8; sleep 2
    tone other.exe wine64-preloader 1900 mic; sleep 1.5
    tone Discord.exe wine64-preloader 3000 mic
    wait $probe
}
# All that can be turned on is, and Discord plays in every way there is: by itself, through the
# PulseAudio server, in Wine, and inside what others play again or record
everything() {
    tone mpv mpv 440
    tone Discord Discord 3000
    pulse_tone vesktop vesktop 3400
    tone Discord.exe wine64-preloader 3000 mic
    tone Effects easyeffects 4200
    tone Recorder recorder 1500 records
    tone Zoom zoom 1900
    tone Chromium electron37 2300
    tone Firefox firefox 700 mic
    pw-loopback --capture-props='{ stream.capture.sink = true target.object = speakers }' \
        --playback-props='{ target.object = othersink }' >>tone.log 2>&1 & tones+=("$!")
    sleep 1.5
    probe everything 8 --audio-allow Effects --audio-allow Recorder --audio-allow pw-loopback \
        --switch 1.5 on all --switch 1.6 call-on all
    sleep 4; snapshot everything
    wait $probe
}
# Turned off and on while it plays; Discord is asked for too
switch() {
    tone mpv mpv 440; tone Music musicplayer 700; tone Discord Discord 3000
    sleep 1; probe switch 8 --switch 1 on Discord --switch 2.5 off mpv --switch 5 on mpv
    wait $probe
}
# The same, before it ever plays
exclude() {
    tone mpv mpv 440; tone Music musicplayer 700
    sleep 1; probe exclude 5 --audio-exclude mpv --audio-allow mpv --switch 2.5 on mpv
    wait $probe
}
# A browser starts a call, is kept in it, and no longer
incall() {
    tone Music musicplayer 700; tone Firefox firefox 440
    sleep 1; probe incall 9 --switch 5 call-on Firefox --switch 7 call-off Firefox; sleep 2
    tone Firefox firefox 1900 mic
    wait $probe
}
# A game opens the microphone for its voice chat
gamemic() {
    tone Game game 440
    sleep 1; probe gamemic 6; sleep 2
    tone Game game 1900 mic
    wait $probe
}
crash() {
    tone mpv mpv 440; tone Discord Discord 3000
    sleep 1; probe crash 16; sleep 3
    kill -9 $pw; sleep 1; stop $wp $pulse; quiet
    sleep 1.5; daemon
    tone Discord Discord 3000; tone mpv mpv 440
    wait $probe
}
# Only the session manager dies
manager() {
    tone mpv mpv 440; tone Discord Discord 3000
    sleep 1; probe manager 9; sleep 2.5
    kill -9 $wp; sleep 1.5; wireplumber >>wireplumber.log 2>&1 & wp=$!
    wait $probe
}

scenarios=("$@")
[ ${#scenarios[@]} -gt 0 ] || scenarios=(mix control reopen late becomes mic everything switch exclude incall gamemic wine churn intruder stuck manager crash)
daemon
for scenario in "${scenarios[@]}"; do echo "== $scenario"; "$scenario"; quiet; done
# What the probe refuses
mkdir -p repo/.git
./audio-probe --out /work/repo/a.wav --seconds 1 >refused.txt 2>&1 && echo "wrote in a repository" >>refused.txt
touch exists.wav; ./audio-probe --out /work/exists.wav --seconds 1 >>refused.txt 2>&1
./audio-probe --out /work/long.wav --seconds 61 >>refused.txt 2>&1
./audio-probe --list --audio-allow Vesktop >>refused.txt 2>&1
tone mpv mpv 440; tone Discord Discord 3000; sleep 1
./audio-probe --list --seconds 1 >list.txt 2>&1
quiet
stop $wp $pulse $pw
true

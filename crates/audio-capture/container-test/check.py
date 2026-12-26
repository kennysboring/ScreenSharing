"""Checks what run.sh's scenarios recorded: which tones are there, when, and that nothing else
in the graph changed."""

import json
import os
import sys
import wave

import numpy as np

work, *only = sys.argv[1:]
RATE = 48000
WINDOW = RATE // 100  # 10 ms
failures = 0


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"  {'ok  ' if ok else 'FAIL'} {name}{': ' + detail if detail else ''}")


def path(name):
    return os.path.join(work, name)


def load(name):
    with wave.open(path(name)) as w:
        assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (RATE, 2, 2)
        return np.frombuffer(w.readframes(w.getnframes()), "<i2").reshape(-1, 2) / 32768


def level(sound, freq):
    """The amplitude of `freq` in each 10 ms window, every 2.5 ms, the louder channel's."""
    step = WINDOW // 4
    t = np.arange(WINDOW)
    probe = np.blackman(WINDOW) * np.exp(-2j * np.pi * freq * t / RATE)
    probe /= np.blackman(WINDOW).sum() / 2
    count = max(0, (len(sound) - WINDOW) // step + 1)
    index = np.arange(count)[:, None] * step + t
    return np.max([np.abs(sound[:, c][index] @ probe) for c in range(2)], axis=0)


def seconds(name, freq, threshold=0.1):
    """For how long, and where first, `freq` is there: a tone's amplitude is 0.2."""
    found = level(load(name), freq) > threshold
    return found.sum() * 0.0025


def absent(name, freq, who):
    """Not for one window: clicks when others start and stop reach every frequency, so a leak is
    what stands out of the levels beside it."""
    sound = load(name)
    here = level(sound, freq)
    beside = np.maximum(level(sound, freq - 450), level(sound, freq + 450))
    leak = np.maximum(here - 1.5 * beside, 0)
    check(f"{who} ({freq} Hz) never there", leak.max() < 0.002, f"highest {leak.max():.5f}")


def present(name, freq, low, high, who):
    s = seconds(name, freq)
    check(f"{who} ({freq} Hz) there for {low}-{high} s", low <= s <= high, f"{s:.2f} s")


def gaps(name, freq):
    """The silences of `freq` between its first and last appearance, in s."""
    there = np.flatnonzero(level(load(name), freq) > 0.1)
    jumps = np.diff(there)
    return [round(float(j) * 0.0025, 3) for j in jumps if j > 1]


def text(name):
    with open(path(name)) as f:
        return f.read()


def graph(name):
    """What must not change: links between others, volumes, and the metadata (default output,
    targets)."""
    with open(path(name)) as f:
        objects = json.load(f)
    nodes = {o["id"]: o["info"]["props"] for o in objects if o["type"].endswith(":Node")}
    own = {i for i, p in nodes.items() if p.get("node.name") in ("screensharing-audio", "pw-record")}
    links, volumes, metadata = set(), {}, {}
    for o in objects:
        if o["type"].endswith(":Link"):
            i = o["info"]
            if i["input-node-id"] not in own:
                links.add((i["output-port-id"], i["input-port-id"]))
        elif o["type"].endswith(":Node") and o["id"] not in own:
            for p in o["info"].get("params", {}).get("Props", []):
                for key in ("volume", "mute", "channelVolumes", "softVolumes", "monitorVolumes"):
                    if key in p:
                        volumes[o["id"], key] = p[key]
        elif o["type"].endswith(":Metadata"):
            for m in o.get("metadata", []):
                if m["subject"] not in own:
                    metadata[o["props"]["metadata.name"], m["subject"], m["key"]] = m["value"]
    into = [o["info"] for o in objects if o["type"].endswith(":Link")]
    captured = {
        link["output-node-id"]
        for link in into
        if nodes.get(link["input-node-id"], {}).get("node.name") == "screensharing-audio"
    }
    return links, volumes, metadata, captured


def mix():
    for freq, who in ((440, "mpv"), (700, "Music"), (1100, "a PulseAudio player")):
        present("mix.wav", freq, 4.5, 5.0, who)
    for freq, who in ((3000, "Discord"), (3400, "vesktop"), (2300, "electron"), (1900, "Firefox")):
        absent("mix.wav", freq, who)
    before, during, after = (graph(f"mix-{when}.json") for when in ("before", "during", "after"))
    check("the capture was linked", len(during[3]) == 3, f"{len(during[3])} programs")
    for index, what in enumerate(("links", "volumes", "metadata")):
        check(f"others' {what} unchanged", before[index] == during[index] == after[index]
              and len(before[index]) > 0, f"{len(before[index])}")
    # The speakers: the tones go on without a break when the capture comes and goes
    with open(path("mix-heard.wav"), "rb") as f:
        raw = f.read()
    heard = np.frombuffer(raw[raw.index(b"data") + 8:][: len(raw) // 8 * 8 - 800], "<f4").reshape(-1, 2)
    for freq in (440, 700, 3000):
        there = level(heard, freq)[40:-40]
        check(f"{freq} Hz in the speakers never dips", there.min() > 0.9 * np.median(there),
              f"{len(there) * 0.0025:.1f} s, lowest {there.min() / np.median(there):.3f} of the usual")


def control():
    present("control.wav", 3000, 2.5, 3, "an allowed program")


def reopen():
    absent("reopen.wav", 3000, "Discord")
    present("reopen.wav", 440, 4.5, 6, "mpv, twice")
    check("mpv closed once", len([g for g in gaps("reopen.wav", 440) if g > 1]) == 1)
    check("Music has no gap", gaps("reopen.wav", 700) == [], str(gaps("reopen.wav", 700)))


def late():
    absent("late.wav", 3000, "Discord, named late")
    present("late.wav", 440, 2.2, 3.2, "mpv, once it gave its name")


def becomes():
    absent("becomes.wav", 3000, "Game that became Discord, 25 times")
    present("becomes.wav", 440, 10, 18, "Game before that")
    lost = [g for g in gaps("becomes.wav", 700)]
    check("Music lost less than 0.25 s each time", len(lost) <= 26 and max(lost, default=0) < 0.25,
          f"{len(lost)} gaps, longest {max(lost, default=0)} s")


def mic():
    absent("mic.wav", 3000, "Firefox in a call")
    present("mic.wav", 440, 5, 6.7, "Firefox outside the call")
    check("Firefox out while it records", max(gaps("mic.wav", 440), default=0) > 2, str(gaps("mic.wav", 440)))


def churn():
    absent("churn.wav", 3000, "Discord, 60 times")
    present("churn.wav", 440, 0.5, 6, "mpv")
    print(f"       Music's gaps: {gaps('churn.wav', 700)}")


def intruder():
    absent("intruder.wav", 3000, "Discord, linked by hand")
    present("intruder.wav", 700, 4, 8, "Music")
    music = {line.split()[0] for line in text("intruder-music.txt").splitlines()}
    linked = [port for port in text("intruder-links.txt").split() if port not in music]
    check("the links by hand were made", len(linked) >= 10, f"{len(linked)}")


def stuck():
    absent("stuck.wav", 3000, "Discord, whose links could not be removed")
    during, after = text("stuck-during.txt").split(), text("stuck-after.txt").split()
    check("the links stayed while refused", len(during) == 2, f"{len(during)}")
    check("and went once allowed", not after, f"{len(after)}")
    lost = gaps("stuck.wav", 700)
    check("nothing let out meanwhile", len(lost) == 1 and 3 < lost[0] < 4.5, str(lost))


def wine():
    present("wine.wav", 440, 7.5, 8, "deadlock.exe")
    check("deadlock.exe has no gap", gaps("wine.wav", 440) == [], str(gaps("wine.wav", 440)))
    absent("wine.wav", 3000, "Discord.exe")
    absent("wine.wav", 2300, "steamwebhelper")
    absent("wine.wav", 1900, "other.exe, on the microphone")
    printed = text("wine.txt")
    for line in ("captured  deadlock.exe [wine64-preloader]\n",
                 "excluded  Discord.exe [wine64-preloader] (Discord)\n",
                 "excluded  other.exe [wine64-preloader] (using the microphone)\n",
                 "excluded  Chromium [steamwebhelper] (unknown program)\n"):
        check(f"told: {line.strip()}", line in printed)


def manager():
    absent("manager.wav", 3000, "Discord")
    # Its return breaks the capture's node now and then: a new one takes over in about 1 s
    broke = "the capture's node broke" in text("manager.txt")
    print(f"       the capture's node broke: {broke}")
    present("manager.wav", 440, 7 if broke else 8, 9, "mpv")
    lost = max(gaps("manager.wav", 440), default=0)
    check("mpv back at once", lost < (2 if broke else 0.25), f"{lost} s")


def crash():
    absent("crash.wav", 3000, "Discord")
    present("crash.wav", 440, 6, 13, "mpv, before and after")
    check("reconnected", text("crash.txt").count("connected to PipeWire") == 2)


scenarios = only or ["mix", "control", "reopen", "late", "becomes", "mic", "wine", "churn",
                     "intruder", "stuck", "manager", "crash"]
for scenario in scenarios:
    print(scenario)
    globals()[scenario]()
    mode = os.stat(path(f"{scenario}.wav")).st_mode & 0o777
    check("the file is 0600", mode == 0o600, oct(mode))
    check("no title printed", "SECRET" not in text(f"{scenario}.txt"))
print("refusals\n" + text("refused.txt"))
check("nothing written where refused", not os.path.exists(path("repo/a.wav"))
      and not os.path.exists(path("long.wav")) and os.path.getsize(path("exists.wav")) == 0)
print("list\n" + text("list.txt"))
print(f"{failures} failures")
sys.exit(failures > 0)

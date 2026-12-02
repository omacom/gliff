#!/usr/bin/env python3
"""Exercise the real PulseAudio-compatible receiver using synthetic audio.

Pass a receiver command to test transport, or use the local debug binary.
Use --audio-host when the receiver runs on a different audio server.
Requires a running PipeWire/PulseAudio session and parec/pactl.
"""
import argparse
import array
import math
from pathlib import Path
import select
import shlex
import subprocess
import threading
import time


def audio_command(host, *args):
    return ["ssh", "-T", "--", host, shlex.join(args)] if host else list(args)


def test(command, audio_host):
    def pulse(*args):
        return subprocess.check_output(audio_command(audio_host, "pactl", *args), text=True).strip()

    previous = pulse("get-default-source")
    receiver = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    recorder = None
    try:
        assert select.select([receiver.stdout], [], [], 15)[0], "receiver handshake timed out"
        assert receiver.stdout.readline() == b"READY\n"
        source = pulse("get-default-source")
        assert source.startswith("gliff_mic_") and source != previous
        recorder = subprocess.Popen(
            audio_command(audio_host, "parec", "--device", source, "--raw", "--format=s16le",
                          "--rate=48000", "--channels=1", "--latency-msec=30"),
            stdout=subprocess.PIPE,
        )
        captured = bytearray()

        def record():
            while chunk := recorder.stdout.read(4096):
                captured.extend(chunk)

        thread = threading.Thread(target=record, daemon=True)
        thread.start()
        time.sleep(0.6)
        # 20 ms blocks have an integral number of cycles at 400 Hz.
        tone = array.array("h", (int(8000 * math.sin(2 * math.pi * 400 * i / 48000))
                                 for i in range(960))).tobytes()
        start = time.monotonic()
        for index in range(150):
            if index == 60:
                time.sleep(0.08)
            receiver.stdin.write(tone)
            receiver.stdin.flush()
            time.sleep(max(0, start + (index + 1) * 0.02 - time.monotonic()))
        receiver.stdin.close()
        assert receiver.wait(timeout=10) == 0
        recorder.terminate()
        recorder.wait(timeout=3)
        thread.join(timeout=3)
        samples = array.array("h")
        samples.frombytes(captured[:len(captured) // 2 * 2])
        active = [i for i, value in enumerate(samples) if abs(value) > 500]
        assert len(active) > 110000, f"lost audio: {len(active)} active samples"
        audible = samples[active[0]:active[-1] + 1]
        gap_count = sum(all(v == 0 for v in audible[i:i + 960])
                        for i in range(0, len(audible) - 960, 960))
        frequency = sum(a <= 0 < b for a, b in zip(audible, audible[1:])) / (len(audible) / 48000)
        assert gap_count == 0 and abs(frequency - 400) < 5, (gap_count, frequency)
        assert source not in pulse("list", "short", "sources")
        assert pulse("get-default-source") == previous
        print(f"PASS: 400 Hz audio ({frequency:.1f} Hz), no 20 ms zero gaps, "
              "80 ms arrival delay, source removed and default restored")
    finally:
        if recorder and recorder.poll() is None:
            recorder.terminate()
            recorder.wait(timeout=3)
        if receiver.poll() is None:
            receiver.terminate()
            receiver.wait(timeout=3)


def lifecycle(command):
    def pulse(*args):
        return subprocess.check_output(["pactl", *args], text=True).strip()

    previous = pulse("get-default-source")
    receiver = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        assert select.select([receiver.stdout], [], [], 15)[0], "receiver handshake timed out"
        assert receiver.stdout.readline() == b"READY\n"
        source = pulse("get-default-source")
        assert source != previous and source.startswith("gliff_mic_")
        second = subprocess.run(command, input=b"", capture_output=True, timeout=10)
        assert second.returncode != 0
        assert pulse("get-default-source") == source
        receiver.terminate()
        assert receiver.wait(timeout=5) == 0
        assert source not in pulse("list", "short", "sources")
        assert pulse("get-default-source") == previous
        print("PASS: exclusive lease, signal cleanup and previous default restoration")
    finally:
        if receiver.poll() is None:
            receiver.terminate()
            receiver.wait(timeout=5)


if __name__ == "__main__":
    root = Path(__file__).resolve().parent.parent
    local = [str(root / "target/debug/gliff-server"), "--microphone-stdio"]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audio-host", help="SSH host on which to inspect and record the virtual source")
    parser.add_argument("command", nargs=argparse.REMAINDER, help="receiver command")
    args = parser.parse_args()
    command = args.command
    if command[:1] == ["--"]:
        command = command[1:]
    if args.audio_host and not command:
        parser.error("--audio-host requires a receiver command")
    test(command or local, args.audio_host)
    if not command:
        lifecycle(local)

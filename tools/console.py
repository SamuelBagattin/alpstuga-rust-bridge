#!/usr/bin/env python3
"""Non-interactive serial console for alpstuga-rust-bridge (ESP32-S3 USB-Serial/JTAG).

`espflash monitor` decodes the firmware's defmt logs but cannot send input without a
terminal. This tool owns the port instead: it optionally sends console commands,
decodes the defmt frames with `defmt-print`, redacts secrets, and stops after a
bounded time or when a line matches.

The setup code of a Matter device is a secret. It is read from a file (mode 600,
outside the repository), sent to the firmware as `pair <code>`, and never printed:
the firmware does not echo console input, and every decoded line goes through the
redaction below before it reaches the terminal or the capture file.

Examples:

  # 60 s of logs, with a reset first, until the Thread role is leader
  tools/console.py --port /dev/cu.usbmodem101 --elf /path/frozen.elf --reset \\
      --duration 60 --until 'role .* -> leader'

  # send the setup code from its file, then capture up to 20 minutes
  tools/console.py --port /dev/cu.usbmodem101 --elf /path/frozen.elf \\
      --secret-file ~/.config/alpstuga-bridge/setup-code --send-delay 2 \\
      --duration 1200 --until 'pairing: (done|failed)' --out capture.log

  # check captures for the secret (prints counts only, never the secret)
  tools/console.py --check --secret-file ~/.config/alpstuga-bridge/setup-code capture*.log

Exit codes: 0 = done (or --until matched), 1 = --check found a secret,
2 = --until did not match before the deadline, 3 = port or tool error.

Dependencies: pyserial (`pip install pyserial`) and `defmt-print`
(`cargo install defmt-print --locked`).
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

try:
    import serial  # pyserial
except ImportError:  # pragma: no cover
    sys.exit("pyserial is missing (pip install pyserial)")


# --- Secrets ---------------------------------------------------------------------------

BASE38 = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-."


def qr_passcode(payload: str) -> int | None:
    """Setup passcode of a `MT:` QR payload (Matter Core spec 5.1.3), or None."""
    if not payload.startswith("MT:"):
        return None
    text = payload[3:]
    data = bytearray()
    i = 0
    try:
        while i < len(text):
            chunk = text[i:i + 5]
            value = 0
            for c in reversed(chunk):
                value = value * 38 + BASE38.index(c)
            nbytes = {5: 3, 4: 2, 2: 1}.get(len(chunk))
            if nbytes is None:
                return None
            data += value.to_bytes(nbytes, "little")
            i += 5
    except ValueError:
        return None
    bits = int.from_bytes(bytes(data), "little")
    # version 3, vendor 16, product 16, flow 2, capabilities 8, discriminator 12, passcode 27
    return (bits >> (3 + 16 + 16 + 2 + 8 + 12)) & ((1 << 27) - 1)


def manual_passcode(code: str) -> int | None:
    """Setup passcode of an 11- or 21-digit manual pairing code, or None."""
    digits = re.sub(r"[\s-]", "", code)
    if not re.fullmatch(r"\d{11}|\d{21}", digits):
        return None
    chunk2 = int(digits[1:6])
    chunk3 = int(digits[6:10])
    return (chunk2 & 0x3FFF) | (chunk3 << 14)


FORBIDDEN = {0, 11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777,
             88888888, 99999999, 12345678, 87654321}


def _other_passcode(p: int) -> int:
    """A valid passcode different from `p` (for the wrong-passcode test)."""
    q = p % 99999998 + 1
    while q in FORBIDDEN or q == p:
        q = q % 99999998 + 1
    return q


def _verhoeff(digits: str) -> str:
    d = [[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], [1, 2, 3, 4, 0, 6, 7, 8, 9, 5], [2, 3, 4, 0, 1, 7, 8, 9, 5, 6],
         [3, 4, 0, 1, 2, 8, 9, 5, 6, 7], [4, 0, 1, 2, 3, 9, 5, 6, 7, 8], [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
         [6, 5, 9, 8, 7, 1, 0, 4, 3, 2], [7, 6, 5, 9, 8, 2, 1, 0, 4, 3], [8, 7, 6, 5, 9, 3, 2, 1, 0, 4],
         [9, 8, 7, 6, 5, 4, 3, 2, 1, 0]]
    p = [[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], [1, 5, 7, 6, 2, 8, 3, 0, 9, 4], [5, 8, 0, 3, 7, 9, 6, 1, 4, 2],
         [8, 9, 1, 6, 0, 4, 3, 5, 2, 7], [9, 4, 5, 3, 1, 2, 6, 8, 7, 0], [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
         [2, 7, 9, 3, 8, 0, 6, 4, 1, 5], [7, 0, 4, 6, 9, 1, 3, 2, 5, 8]]
    inv = [0, 4, 3, 2, 1, 5, 6, 7, 8, 9]
    c = 0
    for i, ch in enumerate(reversed(digits)):
        c = d[c][p[(i + 1) % 8][int(ch)]]
    return str(inv[c])


def wrong_code(secret: str) -> str:
    """The same onboarding payload (same discriminator) with another passcode."""
    if secret.startswith("MT:"):
        text = secret[3:]
        data = bytearray()
        sizes = []
        for i in range(0, len(text), 5):
            chunk = text[i:i + 5]
            value = 0
            for c in reversed(chunk):
                value = value * 38 + BASE38.index(c)
            n = {5: 3, 4: 2, 2: 1}[len(chunk)]
            sizes.append(n)
            data += value.to_bytes(n, "little")
        bits = int.from_bytes(bytes(data), "little")
        shift = 3 + 16 + 16 + 2 + 8 + 12
        old = (bits >> shift) & ((1 << 27) - 1)
        bits &= ~(((1 << 27) - 1) << shift)
        bits |= _other_passcode(old) << shift
        data = bits.to_bytes(len(data), "little")
        out, pos = "", 0
        for n in sizes:
            value = int.from_bytes(data[pos:pos + n], "little")
            pos += n
            for _ in range({3: 5, 2: 4, 1: 2}[n]):
                out += BASE38[value % 38]
                value //= 38
        return "MT:" + out
    digits = re.sub(r"[\s-]", "", secret)
    old = manual_passcode(digits)
    assert old is not None
    q = _other_passcode(old)
    chunk2 = (int(digits[1:6]) & ~0x3FFF) | (q & 0x3FFF)
    body = digits[0] + f"{chunk2:05}" + f"{q >> 14:04}" + digits[10:-1]
    return body + _verhoeff(body)


def secret_strings(secret: str) -> list[str]:
    """Every textual form of the secret that must never appear in a capture."""
    forms = {secret}
    digits = re.sub(r"[\s-]", "", secret)
    if digits.isdigit():
        forms.add(digits)
    passcode = qr_passcode(secret) if secret.startswith("MT:") else manual_passcode(secret)
    if passcode is not None:
        forms.add(str(passcode))
        forms.add(f"{passcode:08}")
    # Longest first, so that a longer form is replaced before one of its parts.
    return sorted((f for f in forms if len(f) >= 6), key=len, reverse=True)


GENERIC = [
    (re.compile(r"MT:[0-9A-Z.\-]{8,}"), "MT:<redacted>"),
    (re.compile(r"(?<!\d)\d{4}-?\d{3}-?\d{4}(?:-?\d{5}-?\d{5})?(?!\d)"), "<code redacted>"),
    (re.compile(r"(?i)\b(pair)\s+\S+"), r"\1 <redacted>"),
]


class Redactor:
    def __init__(self, secret: str | None):
        self.exact = secret_strings(secret) if secret else []

    def __call__(self, line: str) -> str:
        for form in self.exact:
            line = line.replace(form, "<secret redacted>")
        for rx, repl in GENERIC:
            line = rx.sub(repl, line)
        return line


def read_secret(path: str) -> str:
    p = Path(path).expanduser()
    mode = p.stat().st_mode & 0o777
    if mode & 0o077:
        sys.exit(f"{p}: mode {mode:o}, expected 600 (chmod 600 '{p}')")
    secret = p.read_text().strip()
    if not secret:
        sys.exit(f"{p}: empty")
    if qr_passcode(secret) is None and manual_passcode(secret) is None:
        sys.exit(f"{p}: neither an MT: QR payload nor an 11/21-digit manual code (content not shown)")
    if not secret.startswith("MT:"):
        digits = re.sub(r"[\s-]", "", secret)
        if _verhoeff(digits[:-1]) != digits[-1]:
            sys.exit(f"{p}: the check digit of the manual code does not match (content not shown)")
    return secret


# --- Port --------------------------------------------------------------------------------

def open_port(port: str) -> serial.Serial:
    """Opens the USB-Serial/JTAG without resetting the chip.

    Opening with both lines inactive passes through "RTS active, DTR inactive" (pyserial
    applies DTR then RTS), which the USB-Serial/JTAG treats as a reset. Open with both
    lines active, then release RTS before DTR, like esp-idf-monitor.
    """
    ser = serial.Serial()
    ser.port = port
    ser.baudrate = 115200
    ser.timeout = 0.05
    ser.rts = True
    ser.dtr = True
    ser.open()
    ser.rts = False
    ser.dtr = ser.dtr
    ser.dtr = False
    return ser


def hard_reset(ser: serial.Serial) -> None:
    """Normal boot: BOOT (DTR) inactive, pulse on EN (RTS), like esptool."""
    ser.dtr = False
    ser.rts = True
    time.sleep(0.2)
    ser.rts = False


def send_line(ser: serial.Serial, line: str) -> None:
    """Sends one console line in 32-byte chunks (the RX FIFO holds 64 bytes)."""
    data = line.encode() + b"\n"
    for i in range(0, len(data), 32):
        ser.write(data[i:i + 32])
        ser.flush()
        time.sleep(0.05)


# --- Capture -----------------------------------------------------------------------------

class Capture:
    def __init__(self, args: argparse.Namespace, redact: Redactor):
        self.args = args
        self.redact = redact
        self.until = re.compile(args.until) if args.until else None
        self.send_after = re.compile(args.send_after) if args.send_after else None
        self.matched_at: float | None = None
        self.send_trigger = threading.Event()
        self.lines: list[str] = []
        self.lock = threading.Lock()
        out = Path(args.out) if args.out else None
        if out:
            out.parent.mkdir(parents=True, exist_ok=True)
        self.out = open(out, "w", encoding="utf-8") if out else None

    def emit(self, line: str) -> None:
        line = self.redact(line.rstrip("\r\n"))
        self.lines.append(line)
        with self.lock:
            if self.out:
                self.out.write(line + "\n")
                self.out.flush()
            if not self.args.quiet:
                print(line, flush=True)
        if self.until and self.matched_at is None and self.until.search(line):
            self.matched_at = time.monotonic()
        if self.send_after and self.send_after.search(line):
            self.send_trigger.set()


def run(args: argparse.Namespace) -> int:
    secret = read_secret(args.secret_file) if args.secret_file else None
    redact = Redactor(secret)
    if shutil.which("defmt-print") is None:
        print("defmt-print not found (cargo install defmt-print --locked)", file=sys.stderr)
        return 3
    cap = Capture(args, redact)
    decoder = subprocess.Popen(
        ["defmt-print", "-e", args.elf, "--log-format", "{t} {L} {s}", "stdin"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=False,
    )

    def pump_decoder() -> None:
        assert decoder.stdout is not None
        for raw in decoder.stdout:
            cap.emit(raw.decode("utf-8", errors="replace"))

    threading.Thread(target=pump_decoder, daemon=True).start()

    try:
        ser = open_port(args.port)
    except (serial.SerialException, OSError) as exc:
        print(f"cannot open {args.port}: {exc}", file=sys.stderr)
        decoder.kill()
        return 3
    if args.reset:
        hard_reset(ser)

    commands = list(args.send)
    if secret is not None and not args.step:
        commands.append("pair " + secret + (" " + args.pair_suffix if args.pair_suffix else ""))
    start = time.monotonic()
    deadline = start + args.duration
    sent = not commands
    steps = list(args.step)
    step_i = 0
    step_started = 0.0
    step_from = 0
    steps_started = False
    wrong = wrong_code(secret) if secret and any(x.startswith("pair-wrong") for x in steps) else None
    if wrong:
        redact.exact = sorted(set(redact.exact) | set(secret_strings(wrong)), key=len, reverse=True)
    text = bytearray()
    frame = bytearray()
    in_frame = False
    pending_ff = False
    exit_code = 0
    try:
        while True:
            now = time.monotonic()
            if now >= deadline:
                break
            if cap.matched_at is not None and now >= cap.matched_at + args.grace:
                break
            if not sent and (cap.send_trigger.is_set() if cap.send_after else now >= start + args.send_delay):
                for c in commands:
                    send_line(ser, c)
                    time.sleep(args.send_gap)
                cap.emit(f"[console.py] sent {len(commands)} command(s)" + (" (setup code from file, not shown)" if secret else ""))
                sent = True
            if steps and not steps_started and (cap.send_trigger.is_set() if cap.send_after else now >= start + args.send_delay):
                steps_started = True
                step_started, step_from = now, len(cap.lines)
            while steps_started and step_i < len(steps):
                step = steps[step_i]
                kind, _, rest = step.partition("=") if step.startswith(("until=", "sleep=", "send=")) else step.partition(" ")
                done = True
                if kind == "until":
                    done = any(re.search(rest, ln) for ln in cap.lines[step_from:])
                elif kind == "sleep":
                    done = now >= step_started + float(rest)
                elif kind == "send":
                    send_line(ser, rest)
                    cap.emit(f"[console.py] step {step_i + 1}: sent `{rest}`")
                elif kind in ("pair", "pair-wrong"):
                    if secret is None:
                        cap.emit("[console.py] pair step without --secret-file")
                        return 3
                    payload = secret if kind == "pair" else wrong
                    send_line(ser, "pair " + payload + (" " + rest if rest else ""))
                    del payload
                    what = "the setup code" if kind == "pair" else "a WRONG passcode (same discriminator)"
                    cap.emit(f"[console.py] step {step_i + 1}: sent {what} (not shown)" + (f", options `{rest}`" if rest else ""))
                else:
                    cap.emit(f"[console.py] unknown step `{step}`")
                    return 3
                if not done:
                    break
                step_i += 1
                step_started, step_from = now, len(cap.lines)
            if steps and step_i >= len(steps) and cap.matched_at is None and not cap.until:
                break
            try:
                chunk = ser.read(4096)
            except (serial.SerialException, OSError) as exc:
                cap.emit(f"[console.py] port error: {exc}")
                exit_code = 3
                break
            for b in chunk:
                if in_frame:
                    frame.append(b)
                    if b == 0:
                        assert decoder.stdin is not None
                        decoder.stdin.write(bytes(frame))
                        decoder.stdin.flush()
                        frame.clear()
                        in_frame = False
                    continue
                if pending_ff:
                    pending_ff = False
                    if b == 0:
                        in_frame = True
                        continue
                    text.append(0xFF)
                if b == 0xFF:
                    pending_ff = True
                    continue
                text.append(b)
                if b == ord("\n"):
                    cap.emit("[text] " + text.decode("utf-8", errors="replace"))
                    text.clear()
    finally:
        ser.close()
        time.sleep(0.3)
        if decoder.stdin:
            decoder.stdin.close()
        try:
            decoder.wait(timeout=3)
        except subprocess.TimeoutExpired:
            decoder.kill()
        time.sleep(0.2)
        if cap.out:
            cap.out.close()
    if exit_code:
        return exit_code
    if cap.until and cap.matched_at is None:
        print(f"[console.py] --until not matched within {args.duration:g} s", file=sys.stderr)
        return 2
    return 0


def check(args: argparse.Namespace) -> int:
    secret = read_secret(args.secret_file) if args.secret_file else None
    forms = secret_strings(secret) if secret else []
    found = 0
    for name in args.files:
        content = Path(name).read_text(errors="replace")
        hits = sum(content.count(f) for f in forms)
        generic = sum(len(rx.findall(content)) for rx, _ in GENERIC[:2])
        print(f"{name}: {hits} secret form(s), {generic} code-shaped string(s)")
        found += hits + generic
    return 1 if found else 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", help="serial port, e.g. /dev/cu.usbmodem101 (required, never guessed)")
    ap.add_argument("--elf", help="ELF of the running firmware (a frozen copy during a series)")
    ap.add_argument("--reset", action="store_true", help="hard reset after opening the port")
    ap.add_argument("--duration", type=float, default=30.0, help="maximum capture time in seconds")
    ap.add_argument("--until", help="regex: stop once a decoded line matches")
    ap.add_argument("--grace", type=float, default=2.0, help="seconds captured after --until matched")
    ap.add_argument("--send", action="append", default=[], help="console command to send (repeatable)")
    ap.add_argument("--secret-file", help="file holding the setup code (mode 600); sent as `pair <code>`")
    ap.add_argument("--step", action="append", default=[],
                    help="scripted step (repeatable, in order): `pair [opts]`, `pair-wrong [opts]`, "
                         "`send=<command>`, `until=<regex>`, `sleep=<seconds>`")
    ap.add_argument("--pair-suffix", help="appended to the pair command, e.g. scan=30")
    ap.add_argument("--send-delay", type=float, default=2.0, help="seconds before sending (default 2)")
    ap.add_argument("--send-after", help="regex: send once a decoded line matches, instead of a delay")
    ap.add_argument("--send-gap", type=float, default=0.5, help="seconds between commands")
    ap.add_argument("--out", help="capture file (redacted)")
    ap.add_argument("--quiet", action="store_true", help="do not copy the capture to stdout")
    ap.add_argument("--check", action="store_true", help="scan FILES for the secret and code-shaped strings")
    ap.add_argument("files", nargs="*", help="files for --check")
    args = ap.parse_args()
    if args.check:
        return check(args)
    if not args.port or not args.elf:
        ap.error("--port and --elf are required")
    if not os.path.exists(args.elf):
        ap.error(f"{args.elf}: not found")
    return run(args)


if __name__ == "__main__":
    # Only ever an integer: a string passed to sys.exit would be printed unredacted.
    rc = main()
    sys.exit(rc if isinstance(rc, int) else 3)

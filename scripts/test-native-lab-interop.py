"""Drive the Unix control stream across the actual Go and Rust test binaries."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


rust, bridge = (str(Path(arg).resolve()) for arg in sys.argv[1:])


def run_fixture(fixture_name, bridge_test, directory, hold_dialog=False):
    socket = directory / "turn.sock"
    ogg = directory / "synthetic.ogg"
    env = dict(os.environ, YAJARVIS_TEST_SOCKET=str(socket), YAJARVIS_TEST_OGG=str(ogg),
               YAJARVIS_TEST_HOLD_DIALOG="1" if hold_dialog else "0")
    fixture = subprocess.Popen(
        [rust, "--ignored", "--exact", f"native_lab::unix::tests::{fixture_name}"], env=env,
    )
    try:
        for _ in range(100):
            if socket.is_socket():
                break
            if fixture.poll() is not None:
                raise RuntimeError("Rust fixture quit before opening the socket")
            time.sleep(0.05)
        else:
            raise RuntimeError("Rust fixture did not expose the socket")
        subprocess.run([bridge, "-test.run", f"^{bridge_test}$"], env=env, check=True, timeout=12)
        if fixture.wait(timeout=12) != 0:
            raise RuntimeError("Rust fixture failed")
    finally:
        if fixture.poll() is None:
            fixture.kill()
            fixture.wait(timeout=5)
        socket.unlink(missing_ok=True)
    return ogg


with tempfile.TemporaryDirectory(prefix="yajarvis-interop-") as tmp:
    directory = Path(tmp)
    run_fixture("bridge_socket_fixture", "TestJarvisLabRustInterop", directory)
    for hold_dialog in (False, True):
        ogg = run_fixture("bridge_opus_fixture", "TestJarvisLabRustOpusInterop", directory, hold_dialog)
        decoded = subprocess.run(
            ["ffmpeg", "-v", "error", "-xerror", "-i", ogg, "-f", "s16le", "-acodec", "pcm_s16le", "-"],
            capture_output=True, check=True, timeout=12,
        ).stdout
        assert len(decoded) == 4853 * 2, "Opus pre-skip or final trim changed the sample count"
        samples = [int.from_bytes(decoded[i:i + 2], "little", signed=True) for i in range(0, len(decoded), 2)]
        assert max(samples) > 5000 and min(samples) < -5000, "decoded signal lost the input tone"
        print(f"Native TtsSpeak decoded all 4853 original samples (held dialog: {hold_dialog})")

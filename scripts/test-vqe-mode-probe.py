"""Exercise the optional VQE-mode observer against a synthetic shared library."""

import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
FLAGS = ["-std=c11", "-Wall", "-Wextra", "-Werror"]
LIBRARY = r"""
#include <errno.h>
#include <stdbool.h>

void *YandexVqeC_SetASRMode(void *engine, bool enabled) {
    if (errno != EWOULDBLOCK || !enabled)
        return engine;
    errno = EBUSY;
    return 0;
}

void *YandexVqeC_SetCommunicationMode(void *engine, unsigned int mode) {
    if (errno != ESRCH || mode != 2)
        return 0;
    errno = EIO;
    return engine;
}
"""
CALLER = r"""
#include <errno.h>
#include <stdbool.h>

void *YandexVqeC_SetASRMode(void *, bool);
void *YandexVqeC_SetCommunicationMode(void *, unsigned int);

int main(void) {
    int engine;
    errno = EWOULDBLOCK;
    if (YandexVqeC_SetASRMode(&engine, true) || errno != EBUSY)
        return 1;
    errno = ESRCH;
    if (YandexVqeC_SetCommunicationMode(&engine, 2) != &engine || errno != EIO)
        return 2;
    return 0;
}
"""


def gcc(*args, cwd):
    subprocess.run(["gcc", *FLAGS, *args], cwd=cwd, timeout=30, check=True)


with tempfile.TemporaryDirectory(prefix="jarvis-vqe-test-") as tmp:
    directory = Path(tmp)
    (directory / "library.c").write_text(LIBRARY, encoding="ascii")
    (directory / "caller.c").write_text(CALLER, encoding="ascii")
    gcc("-shared", "-fPIC", "library.c", "-o", "libfixture.so", cwd=directory)
    gcc("caller.c", "-L.", "-lfixture", "-Wl,-rpath,$ORIGIN", "-o", "caller", cwd=directory)
    gcc("-shared", "-fPIC", str(ROOT / "station/vqe_mode_probe.c"), "-ldl", "-o", "probe.so", cwd=directory)
    gcc(str(ROOT / "station/vqe_mode_watch.c"), "-o", "watch", cwd=directory)
    env = dict(os.environ, LD_PRELOAD=str(directory / "probe.so"),
               JARVIS_VQE_MODE_SOCKET=str(directory / "test.sock"))
    caller = [str(directory / "caller")]
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
        receiver.bind(env["JARVIS_VQE_MODE_SOCKET"])
        receiver.settimeout(2)
        subprocess.run(caller, env=env, cwd=directory, timeout=5, check=True)
        asr, communication = (receiver.recv(100).decode("ascii").split() for _ in range(2))
        assert asr[0] == communication[0] == "v1"
        assert 0 < int(asr[1]) <= int(communication[1])
        assert asr[2:] == ["asr", "1", "ok"]
        assert communication[2:] == ["communication", "2", "error"]

    # A missing receiver cannot alter the result or block a microphone mode change.
    subprocess.run(caller, env=env, cwd=directory, timeout=5, check=True)

    path = directory / "watch.sock"
    env["JARVIS_VQE_MODE_SOCKET"] = str(path)
    with subprocess.Popen([str(directory / "watch"), str(path), "2"], stdout=subprocess.PIPE,
                          cwd=directory, text=True) as watch:
        for _ in range(50):
            if path.is_socket():
                break
            time.sleep(0.01)
        assert path.is_socket()
        assert path.stat().st_mode & 0o077 == 0
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender:
            sender.sendto(b"v1 1 unknown 0 invalid", str(path))
        subprocess.run(caller, env=env, cwd=directory, timeout=5, check=True)
        output, _ = watch.communicate(timeout=4)
        assert watch.returncode == 0
        labels = [line.split()[2:] for line in output.splitlines()]
        assert labels == [["asr", "1", "ok"], ["communication", "2", "error"]]
        assert not path.exists()

print("VQE observer forwards both calls, preserves results and errno, and emits metadata only")

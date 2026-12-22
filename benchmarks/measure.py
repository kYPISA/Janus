"""Shared measurements for end-to-end CLI benchmarks."""

import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def default_janus():
    root = Path(__file__).resolve().parents[1]
    name = "janus.exe" if os.name == "nt" else "janus"
    packaged = root / name
    return packaged if packaged.is_file() else root / "target/release" / name


def executable(name):
    path = shutil.which(name)
    if not path:
        raise ValueError(f"executable not found: {name}")
    return str(Path(path).resolve())


def version(exe, flag="--version"):
    text = subprocess.check_output([exe, flag], stderr=subprocess.STDOUT)
    return text.decode(errors="replace").strip().splitlines()[0]


def machine():
    cpu = platform.processor()
    if sys.platform == "win32":
        import winreg
        key = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, key) as handle:
            cpu = winreg.QueryValueEx(handle, "ProcessorNameString")[0].strip()
    elif Path("/proc/cpuinfo").exists():
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu = line.partition(":")[2].strip()
                break
    return {
        "os": f"{platform.system()} {platform.release()} {platform.version()}",
        "cpu": cpu, "logical_cpus": os.cpu_count(), "python": platform.python_version(),
    }


def windows_peak(process):
    import ctypes as c
    from ctypes import wintypes

    class Counters(c.Structure):
        _fields_ = [
            ("size", wintypes.DWORD), ("faults", wintypes.DWORD),
            ("peak", c.c_size_t), ("other", c.c_size_t * 7),
        ]

    counters = Counters()
    counters.size = c.sizeof(counters)
    query = c.WinDLL("kernel32").K32GetProcessMemoryInfo
    query.argtypes = [wintypes.HANDLE, c.POINTER(Counters), wintypes.DWORD]
    query.restype = wintypes.BOOL
    if query(int(process._handle), c.byref(counters), counters.size):
        return counters.peak or None
    return None


def measure(command, cwd=None):
    """Include process startup and I/O. Exclude validation and file cleanup."""
    with tempfile.TemporaryFile() as log:
        start = time.perf_counter_ns()
        with subprocess.Popen(command, cwd=cwd, stdin=subprocess.DEVNULL,
                              stdout=log, stderr=subprocess.STDOUT) as child:
            if hasattr(os, "wait4"):
                _, status, usage = os.wait4(child.pid, 0)
                child.returncode = os.waitstatus_to_exitcode(status)
                peak = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
            else:
                child.wait()
                peak = None
            elapsed = (time.perf_counter_ns() - start) / 1e9
            if sys.platform == "win32":
                peak = windows_peak(child)
            if child.returncode:
                log.seek(0)
                raise RuntimeError(f"{Path(command[0]).name} failed ({child.returncode})\n"
                                   + log.read().decode(errors="replace")[-2000:])
    return elapsed, peak


def summarize(measurements, size):
    elapsed = [pair[0] for pair in measurements]
    peaks = [pair[1] for pair in measurements if pair[1]]
    median = statistics.median(elapsed)
    return {
        "seconds": [round(value, 6) for value in elapsed],
        "median_s": round(median, 6),
        "min_s": round(min(elapsed), 6),
        "max_s": round(max(elapsed), 6),
        "mib_per_s": round(size / (1 << 20) / median, 3),
        "max_peak_bytes": max(peaks, default=None),
    }

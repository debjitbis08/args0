#!/usr/bin/env python3
"""args0 COW-forking Python kernel worker (zero external dependencies).

Speaks 4-byte big-endian length-prefixed JSON over stdin/stdout, matching
`args0-kernel::StdioKernel` (and compatible with mcs_workbench's framing).
Cold reviewers can `fork` the main namespace via `os.fork()` (copy-on-write)
and recompute diagnostics without mutating main kernel state.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import struct
import sys
import traceback
import uuid
from typing import Any


def write_frame(fd: int, obj: Any) -> None:
    data = json.dumps(obj).encode("utf-8")
    buf = struct.pack(">I", len(data)) + data
    while buf:
        n = os.write(fd, buf)
        buf = buf[n:]


def read_exact(fd: int, n: int) -> bytes | None:
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = os.read(fd, remaining)
        if not chunk:
            return None
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def read_frame(fd: int) -> Any | None:
    header = read_exact(fd, 4)
    if header is None:
        return None
    (length,) = struct.unpack(">I", header)
    payload = read_exact(fd, length)
    if payload is None:
        return None
    return json.loads(payload.decode("utf-8"))


def summarize_bindings(ns: dict[str, Any]) -> list[dict[str, str]]:
    out = []
    for k, v in ns.items():
        if k.startswith("_"):
            continue
        tname = type(v).__name__
        try:
            shape = getattr(v, "shape", None)
            summary = f"{tname}{tuple(shape)}" if shape is not None else repr(v)[:80]
        except Exception:
            summary = tname
        out.append({"name": k, "kind": tname, "summary": summary})
    return out


def exec_in_namespace(ns: dict[str, Any], code: str) -> dict[str, Any]:
    out_buf = io.StringIO()
    err_buf = io.StringIO()
    error: str | None = None
    with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
        try:
            exec(compile(code, "<args0-cell>", "exec"), ns, ns)
        except Exception:
            error = traceback.format_exc()
    return {
        "stdout": out_buf.getvalue(),
        "stderr": err_buf.getvalue(),
        "error": error,
        "bindings": summarize_bindings(ns),
    }


def fork_child_loop(ns: dict[str, Any], r_fd: int, w_fd: int) -> None:
    try:
        while True:
            req = read_frame(r_fd)
            if req is None or req.get("op") == "close":
                break
            if req.get("op") == "exec":
                res = exec_in_namespace(ns, req.get("code", ""))
                write_frame(w_fd, res)
    finally:
        os._exit(0)


def main() -> None:
    in_fd = sys.stdin.fileno()
    out_fd = sys.stdout.fileno()
    ns: dict[str, Any] = {"__name__": "__main__"}
    forks: dict[str, tuple[int, int, int]] = {}  # fork_id -> (pid, parent_w, parent_r)

    while True:
        req = read_frame(in_fd)
        if req is None:
            break
        op = req.get("op")
        if op == "exec_main":
            write_frame(out_fd, exec_in_namespace(ns, req.get("code", "")))
        elif op == "fork":
            c_r, p_w = os.pipe()
            p_r, c_w = os.pipe()
            pid = os.fork()
            if pid == 0:
                os.close(p_w)
                os.close(p_r)
                fork_child_loop(ns, c_r, c_w)
            else:
                os.close(c_r)
                os.close(c_w)
                fork_id = uuid.uuid4().hex[:12]
                forks[fork_id] = (pid, p_w, p_r)
                write_frame(out_fd, {"fork_id": fork_id})
        elif op == "exec_fork":
            fid = req.get("fork_id")
            if fid not in forks:
                write_frame(out_fd, {"stdout": "", "stderr": "", "error": f"unknown fork {fid}", "bindings": []})
                continue
            _, p_w, p_r = forks[fid]
            write_frame(p_w, {"op": "exec", "code": req.get("code", "")})
            resp = read_frame(p_r)
            write_frame(out_fd, resp or {"stdout": "", "stderr": "", "error": "fork crashed", "bindings": []})
        elif op == "close_fork":
            fid = req.get("fork_id")
            if fid in forks:
                pid, p_w, p_r = forks.pop(fid)
                try:
                    write_frame(p_w, {"op": "close"})
                except OSError:
                    pass
                os.close(p_w)
                os.close(p_r)
                try:
                    os.waitpid(pid, 0)
                except ChildProcessError:
                    pass
            write_frame(out_fd, {"ok": True})
        else:
            write_frame(out_fd, {"error": f"unknown op: {op}"})


if __name__ == "__main__":
    main()

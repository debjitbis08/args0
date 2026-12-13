#!/usr/bin/env python3
"""args0 COW-forking Python kernel worker (zero external dependencies).

Speaks 4-byte big-endian length-prefixed JSON over stdin/stdout, matching
`args0-kernel::StdioKernel` (and compatible with mcs_workbench's framing).
Cold reviewers can `fork` the main namespace via `os.fork()` (copy-on-write)
and recompute diagnostics without mutating main kernel state, then explicitly
promote selected bindings back to main.
"""

from __future__ import annotations

import ast
import base64
import contextlib
import inspect as py_inspect
import io
import json
import os
import pickle
import platform
import select
import signal
import struct
import sys
import time
import traceback
import uuid
from typing import Any

MAX_PROMOTE_BYTES = 64 * 1024 * 1024


class _CellTimeout(BaseException):
    """Raised on SIGALRM to interrupt runaway cells cleanly."""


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
        try:
            chunk = os.read(fd, remaining)
        except InterruptedError:
            continue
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


def compute_size_hint(v: Any) -> str | None:
    try:
        shape = getattr(v, "shape", None)
        if shape is not None and not isinstance(v, type):
            shape_tuple = tuple(int(x) for x in shape)
            nbytes = getattr(v, "nbytes", None)
            if isinstance(nbytes, int):
                return f"{shape_tuple} ({nbytes} B)"
            return f"shape={shape_tuple}"
        if isinstance(v, (bytes, bytearray)):
            return f"{len(v)} B"
        if isinstance(v, (str, list, tuple, dict, set, frozenset)):
            return f"len={len(v)}"
    except Exception:
        return None
    return None


def summarize_bindings(ns: dict[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for k, v in ns.items():
        if k.startswith("_"):
            continue
        tname = type(v).__name__
        try:
            shape = getattr(v, "shape", None)
            if shape is not None and not isinstance(v, type):
                summary = f"{tname}{tuple(shape)}"[:120]
            else:
                summary = repr(v)[:120]
        except Exception:
            summary = tname
        entry: dict[str, Any] = {
            "name": k,
            "kind": tname,
            "summary": summary,
        }
        hint = compute_size_hint(v)
        if hint is not None:
            entry["size_hint"] = hint
        out.append(entry)
    return out


def inspect_in_namespace(ns: dict[str, Any], name: str) -> dict[str, Any]:
    if name not in ns:
        return {
            "found": False,
            "name": name,
            "kind": "",
            "module": None,
            "summary": "",
            "repr": "",
            "size_hint": None,
            "length": None,
            "shape": None,
            "dtype": None,
            "doc": None,
            "attributes": [],
        }

    v = ns[name]
    t = type(v)
    tname = t.__name__
    module = getattr(t, "__module__", None)
    try:
        raw_repr = repr(v)
    except Exception as exc:
        raw_repr = f"<repr failed: {exc}>"

    summary = raw_repr[:120]
    size_hint = compute_size_hint(v)

    length: int | None = None
    if not isinstance(v, type):
        try:
            if isinstance(v, (str, bytes, bytearray, list, tuple, dict, set, frozenset)) or hasattr(
                v, "__len__"
            ):
                length = int(len(v))
        except Exception:
            length = None

    shape_list: list[int] | None = None
    if not isinstance(v, type):
        try:
            raw_shape = getattr(v, "shape", None)
            if raw_shape is not None:
                shape_list = [int(x) for x in raw_shape]
                summary = f"{tname}{tuple(shape_list)}"[:120]
        except Exception:
            shape_list = None

    dtype_str: str | None = None
    if not isinstance(v, type):
        try:
            raw_dtype = getattr(v, "dtype", None)
            if raw_dtype is not None:
                dtype_str = str(raw_dtype)
        except Exception:
            dtype_str = None

    try:
        doc = py_inspect.getdoc(v)
        if doc is not None:
            doc = doc[:2000]
    except Exception:
        doc = None

    try:
        attrs = [a for a in dir(v) if not a.startswith("__")][:60]
    except Exception:
        attrs = []

    return {
        "found": True,
        "name": name,
        "kind": tname,
        "module": module,
        "summary": summary,
        "repr": raw_repr[:8000],
        "size_hint": size_hint,
        "length": length,
        "shape": shape_list,
        "dtype": dtype_str,
        "doc": doc,
        "attributes": attrs,
    }


def exec_in_namespace(
    ns: dict[str, Any], code: str, timeout_secs: float | None = None
) -> dict[str, Any]:
    out_buf = io.StringIO()
    err_buf = io.StringIO()
    value_repr: str | None = None
    error: str | None = None
    t0 = time.monotonic()

    prev_handler = None
    alarm_armed = False

    def _on_alarm(_signum: int, _frame: Any) -> None:
        raise _CellTimeout(f"Cell execution timed out after {timeout_secs}s")

    with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
        try:
            if timeout_secs is not None and timeout_secs > 0:
                prev_handler = signal.signal(signal.SIGALRM, _on_alarm)
                signal.setitimer(signal.ITIMER_REAL, float(timeout_secs))
                alarm_armed = True

            tree = ast.parse(code, "<args0-cell>", "exec")
            if tree.body:
                if isinstance(tree.body[-1], ast.Expr):
                    prefix = ast.Module(body=tree.body[:-1], type_ignores=[])
                    if prefix.body:
                        exec(compile(prefix, "<args0-cell>", "exec"), ns, ns)
                    expr = ast.Expression(body=tree.body[-1].value)
                    val = eval(compile(expr, "<args0-cell>", "eval"), ns, ns)
                    if val is not None:
                        ns["_"] = val
                        value_repr = repr(val)[:4000]
                else:
                    exec(compile(tree, "<args0-cell>", "exec"), ns, ns)
        except _CellTimeout as exc:
            error = str(exc)
        except SystemExit as exc:
            error = f"SystemExit({exc.code})"
        except BaseException:
            error = traceback.format_exc()
        finally:
            if alarm_armed:
                try:
                    signal.setitimer(signal.ITIMER_REAL, 0.0)
                except Exception:
                    pass
                if prev_handler is not None:
                    try:
                        signal.signal(signal.SIGALRM, prev_handler)
                    except Exception:
                        pass

    duration_ms = int((time.monotonic() - t0) * 1000)
    return {
        "stdout": out_buf.getvalue(),
        "stderr": err_buf.getvalue(),
        "value": value_repr,
        "error": error,
        "duration_ms": duration_ms,
        "bindings": summarize_bindings(ns),
        "fork_terminated": False,
    }


def export_bindings_from_namespace(
    ns: dict[str, Any], names: list[str]
) -> dict[str, Any]:
    exported: dict[str, str] = {}
    errors: list[dict[str, str]] = []
    for name in names:
        if name not in ns:
            errors.append({"name": name, "error": f"binding '{name}' not found in fork"})
            continue
        try:
            raw = pickle.dumps(ns[name], protocol=pickle.HIGHEST_PROTOCOL)
        except Exception as exc:
            errors.append({"name": name, "error": f"cannot pickle '{name}': {exc}"})
            continue
        if len(raw) > MAX_PROMOTE_BYTES:
            errors.append(
                {
                    "name": name,
                    "error": f"binding '{name}' exceeds {MAX_PROMOTE_BYTES} byte promote limit ({len(raw)} B)",
                }
            )
            continue
        exported[name] = base64.b64encode(raw).decode("ascii")

    return {
        "exported": exported,
        "errors": errors,
        "bindings": summarize_bindings(ns),
    }


def fork_child_loop(ns: dict[str, Any], r_fd: int, w_fd: int) -> None:
    try:
        while True:
            req = read_frame(r_fd)
            if req is None or req.get("op") == "close":
                break
            op = req.get("op")
            if op == "exec":
                timeout_secs = req.get("timeout_secs")
                res = exec_in_namespace(ns, req.get("code", ""), timeout_secs)
                write_frame(w_fd, res)
            elif op == "export":
                names = req.get("names", [])
                res = export_bindings_from_namespace(ns, names)
                write_frame(w_fd, res)
            elif op == "inspect":
                name = req.get("name", "")
                res = inspect_in_namespace(ns, name)
                write_frame(w_fd, res)
            elif op == "bindings":
                write_frame(w_fd, {"bindings": summarize_bindings(ns)})
            else:
                write_frame(w_fd, {"error": f"unknown fork op: {op}"})
    finally:
        os._exit(0)


def _close_fd_quiet(fd: int) -> None:
    try:
        os.close(fd)
    except OSError:
        pass


def _reap_fork(entry: dict[str, Any], send_close: bool = True) -> None:
    pid = entry["pid"]
    p_w = entry["p_w"]
    p_r = entry["p_r"]
    if send_close:
        try:
            write_frame(p_w, {"op": "close"})
        except OSError:
            pass
    _close_fd_quiet(p_w)
    _close_fd_quiet(p_r)
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass


def _prune_exited_forks(forks: dict[str, dict[str, Any]]) -> None:
    dead: list[str] = []
    for fid, entry in forks.items():
        try:
            wpid, _ = os.waitpid(entry["pid"], os.WNOHANG)
            if wpid != 0:
                dead.append(fid)
        except ChildProcessError:
            dead.append(fid)
    for fid in dead:
        entry = forks.pop(fid)
        _close_fd_quiet(entry["p_w"])
        _close_fd_quiet(entry["p_r"])


def _fork_view(fid: str, entry: dict[str, Any]) -> dict[str, Any]:
    return {
        "fork_id": fid,
        "pid": entry["pid"],
        "label": entry["label"],
        "created_at": entry["created_at"],
        "exec_count": entry["exec_count"],
        "bindings": entry["bindings"],
    }


def main() -> None:
    # Isolate protocol stdin/stdout FDs and route rogue C stdout to stderr.
    proto_in_fd = os.dup(0)
    proto_out_fd = os.dup(1)
    os.set_inheritable(proto_in_fd, False)
    os.set_inheritable(proto_out_fd, False)
    os.dup2(2, 1)

    cwd = os.getcwd()
    if cwd not in sys.path:
        sys.path.insert(0, cwd)

    ns: dict[str, Any] = {"__name__": "__main__"}
    forks: dict[str, dict[str, Any]] = {}

    try:
        while True:
            req = read_frame(proto_in_fd)
            if req is None:
                break
            op = req.get("op")

            if op == "ping":
                write_frame(
                    proto_out_fd,
                    {
                        "ok": True,
                        "pid": os.getpid(),
                        "python_version": platform.python_version(),
                        "executable": sys.executable,
                        "cwd": os.getcwd(),
                    },
                )
            elif op == "status":
                _prune_exited_forks(forks)
                write_frame(
                    proto_out_fd,
                    {
                        "pid": os.getpid(),
                        "python_version": platform.python_version(),
                        "executable": sys.executable,
                        "cwd": os.getcwd(),
                        "bindings": summarize_bindings(ns),
                        "forks": [_fork_view(fid, e) for fid, e in forks.items()],
                    },
                )
            elif op == "exec_main":
                timeout_secs = req.get("timeout_secs")
                write_frame(
                    proto_out_fd,
                    exec_in_namespace(ns, req.get("code", ""), timeout_secs),
                )
            elif op == "fork":
                _prune_exited_forks(forks)
                label = req.get("label")
                if isinstance(label, str):
                    label = label.strip() or None
                else:
                    label = None
                sys.stdout.flush()
                sys.stderr.flush()
                c_r, p_w = os.pipe()
                p_r, c_w = os.pipe()
                for fd in (c_r, p_w, p_r, c_w):
                    os.set_inheritable(fd, False)
                pid = os.fork()
                if pid == 0:
                    _close_fd_quiet(proto_in_fd)
                    _close_fd_quiet(proto_out_fd)
                    _close_fd_quiet(p_w)
                    _close_fd_quiet(p_r)
                    for old_entry in forks.values():
                        _close_fd_quiet(old_entry["p_w"])
                        _close_fd_quiet(old_entry["p_r"])
                    fork_child_loop(ns, c_r, c_w)
                else:
                    _close_fd_quiet(c_r)
                    _close_fd_quiet(c_w)
                    fork_id = uuid.uuid4().hex[:12]
                    created_at = int(time.time())
                    entry = {
                        "pid": pid,
                        "p_w": p_w,
                        "p_r": p_r,
                        "label": label,
                        "created_at": created_at,
                        "exec_count": 0,
                        "bindings": summarize_bindings(ns),
                    }
                    forks[fork_id] = entry
                    write_frame(proto_out_fd, _fork_view(fork_id, entry))
            elif op == "list_forks":
                _prune_exited_forks(forks)
                write_frame(
                    proto_out_fd,
                    {"forks": [_fork_view(fid, e) for fid, e in forks.items()]},
                )
            elif op == "exec_fork":
                fid = req.get("fork_id")
                if fid not in forks:
                    write_frame(
                        proto_out_fd,
                        {
                            "stdout": "",
                            "stderr": "",
                            "value": None,
                            "error": f"unknown fork {fid}",
                            "duration_ms": 0,
                            "bindings": [],
                            "fork_terminated": True,
                        },
                    )
                    continue
                entry = forks[fid]
                timeout_secs = req.get("timeout_secs")
                t0 = time.monotonic()
                try:
                    write_frame(
                        entry["p_w"],
                        {
                            "op": "exec",
                            "code": req.get("code", ""),
                            "timeout_secs": timeout_secs,
                        },
                    )
                except OSError as exc:
                    forks.pop(fid, None)
                    _reap_fork(entry, send_close=False)
                    write_frame(
                        proto_out_fd,
                        {
                            "stdout": "",
                            "stderr": "",
                            "value": None,
                            "error": f"fork {fid} pipe closed: {exc}",
                            "duration_ms": int((time.monotonic() - t0) * 1000),
                            "bindings": [],
                            "fork_terminated": True,
                        },
                    )
                    continue

                resp: dict[str, Any] | None = None
                timed_out_kill = False
                if timeout_secs is not None and float(timeout_secs) > 0:
                    wait_secs = float(timeout_secs) + 1.0
                    ready, _, _ = select.select([entry["p_r"]], [], [], wait_secs)
                    if not ready:
                        timed_out_kill = True
                if timed_out_kill:
                    forks.pop(fid, None)
                    try:
                        os.kill(entry["pid"], signal.SIGKILL)
                    except OSError:
                        pass
                    _reap_fork(entry, send_close=False)
                    write_frame(
                        proto_out_fd,
                        {
                            "stdout": "",
                            "stderr": "",
                            "value": None,
                            "error": f"Fork {fid} timed out after {timeout_secs}s and was terminated",
                            "duration_ms": int((time.monotonic() - t0) * 1000),
                            "bindings": [],
                            "fork_terminated": True,
                        },
                    )
                    continue

                resp = read_frame(entry["p_r"])
                if resp is None:
                    forks.pop(fid, None)
                    _reap_fork(entry, send_close=False)
                    write_frame(
                        proto_out_fd,
                        {
                            "stdout": "",
                            "stderr": "",
                            "value": None,
                            "error": f"fork {fid} crashed or exited",
                            "duration_ms": int((time.monotonic() - t0) * 1000),
                            "bindings": [],
                            "fork_terminated": True,
                        },
                    )
                    continue

                entry["exec_count"] += 1
                entry["bindings"] = resp.get("bindings", [])
                write_frame(proto_out_fd, resp)
            elif op == "promote":
                fid = req.get("fork_id")
                names = req.get("names", [])
                if fid not in forks:
                    write_frame(proto_out_fd, {"error": f"unknown fork {fid}"})
                    continue
                entry = forks[fid]
                try:
                    write_frame(entry["p_w"], {"op": "export", "names": names})
                    resp = read_frame(entry["p_r"])
                except OSError as exc:
                    resp = None
                    forks.pop(fid, None)
                    _reap_fork(entry, send_close=False)
                    write_frame(
                        proto_out_fd,
                        {"error": f"fork {fid} unavailable during promote: {exc}"},
                    )
                    continue
                if resp is None:
                    forks.pop(fid, None)
                    _reap_fork(entry, send_close=False)
                    write_frame(
                        proto_out_fd,
                        {"error": f"fork {fid} crashed during promote"},
                    )
                    continue

                promoted: list[str] = []
                failed: list[dict[str, str]] = list(resp.get("errors", []))
                for name, b64 in resp.get("exported", {}).items():
                    try:
                        ns[name] = pickle.loads(base64.b64decode(b64.encode("ascii")))
                        promoted.append(name)
                    except Exception as exc:
                        failed.append(
                            {"name": name, "error": f"cannot unpickle '{name}': {exc}"}
                        )

                fork_bindings = resp.get("bindings", entry["bindings"])
                entry["bindings"] = fork_bindings
                write_frame(
                    proto_out_fd,
                    {
                        "fork_id": fid,
                        "promoted": promoted,
                        "failed": failed,
                        "main_bindings": summarize_bindings(ns),
                        "fork_bindings": fork_bindings,
                    },
                )
            elif op == "inspect":
                fid = req.get("fork_id")
                name = req.get("name", "")
                if fid is None:
                    write_frame(proto_out_fd, inspect_in_namespace(ns, name))
                else:
                    if fid not in forks:
                        write_frame(proto_out_fd, {"error": f"unknown fork {fid}"})
                        continue
                    entry = forks[fid]
                    try:
                        write_frame(entry["p_w"], {"op": "inspect", "name": name})
                        resp = read_frame(entry["p_r"])
                    except OSError as exc:
                        forks.pop(fid, None)
                        _reap_fork(entry, send_close=False)
                        write_frame(
                            proto_out_fd,
                            {"error": f"fork {fid} unavailable during inspect: {exc}"},
                        )
                        continue
                    if resp is None:
                        forks.pop(fid, None)
                        _reap_fork(entry, send_close=False)
                        write_frame(
                            proto_out_fd,
                            {"error": f"fork {fid} crashed during inspect"},
                        )
                        continue
                    write_frame(proto_out_fd, resp)
            elif op == "close_fork":
                fid = req.get("fork_id")
                if fid in forks:
                    entry = forks.pop(fid)
                    _reap_fork(entry, send_close=True)
                write_frame(proto_out_fd, {"ok": True})
            elif op == "reset_main":
                for fid in list(forks.keys()):
                    entry = forks.pop(fid)
                    _reap_fork(entry, send_close=True)
                ns.clear()
                ns["__name__"] = "__main__"
                write_frame(proto_out_fd, {"ok": True, "bindings": []})
            else:
                write_frame(proto_out_fd, {"error": f"unknown op: {op}"})
    finally:
        for fid in list(forks.keys()):
            entry = forks.pop(fid)
            _reap_fork(entry, send_close=True)
        _close_fd_quiet(proto_in_fd)
        _close_fd_quiet(proto_out_fd)


if __name__ == "__main__":
    main()

"""
Firebat System Module: browser-scrape
A headless Chrome that reads a JS-rendered page, or photographs one.

Chrome needs more memory than the Firebat server has to spare, so it lives on another machine
(`remote.py`, installed by `remote-setup.sh`). This file is the near half: it checks the request,
hands it over SSH to that one command, and turns the reply into the module's envelope. The address
and the key belong to the server, not to the module: `remote` is a Host name in root's ssh config.

Two things come out of the same browser:

  text  (default)      url -> the rendered text, title and outbound links
  picture (screenshot) url OR inline html -> a PNG in the media store

The picture path is deliberately ignorant of what it is photographing: it takes HTML and gives back
an image, so a KaTeX formula, an ECharts plot, a styled table and a social card are all just
"some HTML" to it.
"""
import base64
import json
import os
import subprocess
import sys
import time

SHOT_DIR = os.path.join("data", "browser-shot")
SSH = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=10",
       "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"]


def reply(obj):
    print(json.dumps(obj, ensure_ascii=False))


def fail(key, **params):
    reply({"success": False, "errorKey": key, "errorParams": params})


def parse_viewport(spec):
    """'WxH' -> {width, height}, or None to keep the device's own screen."""
    try:
        w, h = (int(x) for x in str(spec).lower().split("x"))
        if 16 <= w <= 4096 and 16 <= h <= 4096:
            return {"width": w, "height": h}
    except ValueError:
        pass
    return None


def setting(name, fallback):
    try:
        return int(float(os.environ.get(name) or fallback))
    except ValueError:
        return fallback


def sweep_shots(keep_sec=86400, keep_n=200):
    """Old shots are cache, not records — the media store holds anything worth keeping."""
    try:
        files = sorted(((os.path.getmtime(p), p) for p in
                        (os.path.join(SHOT_DIR, n) for n in os.listdir(SHOT_DIR)) if os.path.isfile(p)), reverse=True)
        for i, (mt, p) in enumerate(files):
            if i >= keep_n or time.time() - mt > keep_sec:
                os.remove(p)
    except OSError:
        pass


def main():
    data = json.loads(sys.stdin.buffer.read().decode("utf-8")).get("data", {})
    url, html, shot = data.get("url") or "", data.get("html"), bool(data.get("screenshot"))
    if shot and not url and not html:
        return fail("error.target_required")
    if not shot and not url:
        return fail("error.url_required")

    request = {k: data[k] for k in ("url", "html", "selector", "waitFor", "excludeDomains", "screenshot",
                                    "fullPage", "transparent", "device") if data.get(k) is not None}
    request["timeoutMs"] = min(60000, max(5000, setting("MODULE_TIMEOUT", 30000)))
    request["maxText"] = setting("MODULE_MAXTEXTLENGTH", 50000)
    viewport = parse_viewport(data.get("viewport"))
    if viewport:
        request["viewport"] = viewport
    try:
        scale = float(data["scale"]) if data.get("scale") is not None else None
    except (TypeError, ValueError):
        scale = None
    if scale is None and shot and data.get("device") != "mobile":
        scale = 2.0  # a desktop picture stays crisp when it is enlarged; a phone is already dense
    if scale is not None:
        request["scale"] = min(4.0, max(1.0, scale))

    host = (os.environ.get("MODULE_REMOTE") or "firebat-browser").strip()
    if not host or host.startswith("-"):
        return fail("error.unreachable")
    try:
        p = subprocess.run(SSH + [host], input=json.dumps(request, ensure_ascii=False).encode("utf-8"),
                           capture_output=True, timeout=165)
    except subprocess.TimeoutExpired:
        return fail("error.no_reply")
    except OSError:
        return fail("error.unreachable")
    if p.returncode == 255:
        sys.stderr.write(p.stderr.decode("utf-8", "replace")[-500:])
        return fail("error.unreachable")
    try:
        res = json.loads(p.stdout.decode("utf-8"))
    except ValueError:
        sys.stderr.write(p.stderr.decode("utf-8", "replace")[-500:])
        return fail("error.no_reply")

    png = (res.get("data") or {}).pop("png", None)
    if png:
        os.makedirs(SHOT_DIR, exist_ok=True)
        path = os.path.join(SHOT_DIR, "shot-%d.png" % int(time.time() * 1000)).replace("\\", "/")
        with open(path, "wb") as f:
            f.write(base64.b64decode(png))
        sweep_shots()
        res["data"]["_mediaImport"] = {"path": path, "contentType": "image/png", "filenameHint": "shot"}
    reply(res)


if __name__ == "__main__":
    try:
        main()
    except Exception as e:
        fail("error.runtime", message=str(e))

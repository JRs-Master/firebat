"""The browser half of browser-scrape. It runs on the browser server, not next to Firebat.

Installed there by remote-setup.sh as /srv/browser/remote.py and started by a forced SSH command:
one JSON request on stdin, one JSON reply on stdout, then Chrome is gone. One page at a time.

`device` picks the screen a site is asked to draw for: a desktop, or an Android phone (width,
pixel density, touch, mobile user agent). Both are Korean, in Korean time. It is a plain Chrome that
says it is automated when a page asks: a site that turns automation away is reported, not talked round.
"""
import base64
import fcntl
import json
import re
import subprocess
import sys
import time
from urllib.parse import urlparse

CHROME = "/usr/bin/google-chrome"
LOCK = "/srv/browser/state/lock"
LOCK_WAIT = 60
MAX_REQUEST = 8 * 1024 * 1024
# Ads are never fetched: a machine looking at a page must not count as someone who saw its ads
ADS = re.compile(r"^https?://([\w-]+\.)*(googlesyndication\.com|doubleclick\.net|googleadservices\.com|adservice\.google\.[a-z.]+"
                 r"|adtrafficquality\.google|ads-partners\.coupang\.com|adcr\.naver\.com|ader\.naver\.com|daumcdn\.net/kas|kakaoad\.com|adfit\.\w+)([/:]|$)", re.I)


def fail(key, **params):
    return {"success": False, "errorKey": key, "errorParams": params}


def chrome_major():
    out = subprocess.run([CHROME, "--version"], capture_output=True, text=True, timeout=20).stdout
    m = re.search(r"(\d+)\.", out)
    return m.group(1) if m else "150"


def device_context(name, major):
    ua = "Mozilla/5.0 (%s) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/" + major + ".0.0.0 %sSafari/537.36"
    if name == "mobile":
        # Chrome on Android sends exactly this reduced string for every phone
        return {"viewport": {"width": 412, "height": 915}, "device_scale_factor": 2.625,
                "is_mobile": True, "has_touch": True,
                "user_agent": ua % ("Linux; Android 10; K", "Mobile ")}
    return {"viewport": {"width": 1920, "height": 1080}, "device_scale_factor": 1,
            "user_agent": ua % ("X11; Linux x86_64", "")}


def outbound_links(page, url, exclude):
    base = urlparse(url).netloc
    skip = set(list(exclude) + [base])
    anchors = page.evaluate("""() => Array.from(document.querySelectorAll('a[href]')).map(a => ({
        href: a.href, text: (a.innerText || a.textContent || '').trim() }))""")
    links, seen = [], set()
    for a in anchors:
        href = a.get("href", "")
        host = urlparse(href).netloc
        if not href.startswith("http") or href in seen:
            continue
        if any(host == s or host.endswith("." + s) for s in skip if s):
            continue
        seen.add(href)
        links.append({"href": href, "text": a.get("text", "")})
    return links


def browse(data):
    from playwright.sync_api import TimeoutError as PageTimeout
    from playwright.sync_api import sync_playwright

    url, html = data.get("url") or "", data.get("html")
    selector = data.get("selector")
    want_shot = bool(data.get("screenshot"))
    if url and urlparse(url).scheme not in ("http", "https"):
        return fail("error.url_scheme")
    ctx = device_context(data.get("device") or "pc", chrome_major())
    if data.get("viewport"):
        ctx["viewport"] = data["viewport"]
    if data.get("scale"):
        ctx["device_scale_factor"] = data["scale"]
    timeout_ms = int(data.get("timeoutMs") or 30000)
    wait = data.get("waitFor") or "networkidle"

    with sync_playwright() as p:
        browser = p.chromium.launch(headless=True, executable_path=CHROME, chromium_sandbox=True)
        try:
            context = browser.new_context(locale="ko-KR", timezone_id="Asia/Seoul", service_workers="block", **ctx)
            context.route(ADS, lambda route: route.abort())
            page = context.new_page()
            status, settled = None, True
            if html:
                page.set_content(html, wait_until=wait, timeout=timeout_ms)
            else:
                # A page that never goes quiet (ads, sockets) is still a page: read what is drawn
                first = "load" if wait == "networkidle" else wait
                resp = page.goto(url, wait_until=first, timeout=timeout_ms)
                status = resp.status if resp else None
                if wait == "networkidle":
                    try:
                        page.wait_for_load_state("networkidle", timeout=min(10000, timeout_ms))
                    except PageTimeout:
                        settled = False
                if status is not None and status >= 400:
                    return fail("error.http_status", status=status, url=page.url)
            out = {"url": page.url if url else "(inline html)", "title": page.title(),
                   "device": data.get("device") or "pc", "settled": settled}
            if want_shot:
                target = page.query_selector(selector) if selector else page
                if target is None:
                    return fail("error.selector_not_found", selector=selector)
                opts = {"type": "png", "omit_background": bool(data.get("transparent"))}
                if target is page:
                    opts["full_page"] = bool(data.get("fullPage"))
                out["png"] = base64.b64encode(target.screenshot(**opts)).decode()
                out["viewport"] = "%dx%d" % (ctx["viewport"]["width"], ctx["viewport"]["height"])
                out["scale"] = ctx["device_scale_factor"]
            else:
                if selector:
                    el = page.query_selector(selector)
                    if el is None:
                        return fail("error.selector_not_found", selector=selector)
                    text = el.inner_text()
                else:
                    text = page.evaluate("() => document.body ? document.body.innerText : ''") or ""
                out["text"] = text.strip()[:int(data.get("maxText") or 50000)]
                links = outbound_links(page, page.url, data.get("excludeDomains") or [])
                out["links"] = links[:10]
                out["firstLink"] = links[0] if links else None
            return {"success": True, "data": out}
        except PageTimeout:
            return fail("error.page_timeout", seconds=round(timeout_ms / 1000))
        finally:
            browser.close()


def main():
    try:
        data = json.loads(sys.stdin.buffer.read(MAX_REQUEST).decode("utf-8"))
        with open(LOCK, "w") as lock:
            end = time.time() + LOCK_WAIT
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.time() > end:
                        print(json.dumps(fail("error.busy")))
                        return
                    time.sleep(0.5)
            reply = browse(data)
    except Exception as e:  # the caller gets the reason, never a bare exit code
        reply = fail("error.runtime", message=str(e).split("\n")[0][:300])
    print(json.dumps(reply, ensure_ascii=False))


if __name__ == "__main__":
    main()

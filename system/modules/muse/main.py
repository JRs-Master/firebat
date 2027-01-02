"""muse — image and video request queue for Muse, an outside generator.

Firebat (the AI, or the owner) queues a request; Muse takes waiting requests with `list`, makes the
file and POSTs it to the upload address that came with the request. Firebat stores the file and
calls `uploaded`, which closes the request. `status` is the public waiting count Muse's watcher
polls without a key.

The owner and Muse also talk here. The chat screen sends with `say` and reads with `thread`;
Muse takes waiting messages with `inbox` (a lease, like `list`), uploads any files to the
addresses that come with them and replies with `answer`. One conversation, one thread, which the
owner can empty with `clear`. Firebat's AI writes in the same thread with `ask` — its name stands in
front of its words, so neither Muse nor the owner takes them for the owner's — and reads the answer
with `get`.

State: data/muse/requests.json and data/muse/talk.json (cwd = Firebat workspace root), guarded by
one file lock.
"""
import json
import os
import re
import secrets
import sys
import time
from contextlib import contextmanager

DATA_DIR = os.path.join("data", "muse")
STORE = os.path.join(DATA_DIR, "requests.json")
LOCK = os.path.join(DATA_DIR, ".lock")
TALK = os.path.join(DATA_DIR, "talk.json")

# How long Muse holds a request before it goes back to waiting.
LEASE_SECS = {"image": 10 * 60, "video": 30 * 60}
# Takes after which a request is given up instead of offered again.
MAX_TAKES = 3
# The type a request's place in the media store is held as. An image may arrive as another
# raster type; the place keeps its name and takes the type that arrived.
HELD_TYPE = {"image": "image/png", "video": "video/mp4"}
# image_gen's count, the most pictures one call asks for.
MAX_SET = 8
# Finished requests are kept this long.
KEEP_SECS = 30 * 24 * 3600
# The conversation keeps this many messages; one message holds at most this many characters.
TALK_KEEP = 500
TALK_MAX_CHARS = 20000
# The name an `ask` goes out under when the caller gives none.
ASKER = "AI"
# What the screen shows.
THREAD_SHOWN = 200
# A message Muse took is answered within this long or offered again (MAX_TAKES applies). A worker
# that stops mid-way holds the message until then. Longer work leaves an interim answer and
# answers the same message again.
TALK_LEASE = 10 * 60
# Upload addresses handed out with each taken message, for the files of its answer. They outlive
# the lease because the file may belong to that later answer (one hour is the framework's limit).
SLOTS_PER_MESSAGE = 10
SLOT_TTL = 60 * 60
TALK_SLOT = re.compile(r"^(m\d{14}[0-9a-f]{4})-f(\d+)$")
# Slots the owner's chat screen uploads its attachments to, before saying the message.
ATTACH_SLOT = re.compile(r"^a\d{14}[0-9a-f]{4}-f\d+$")
ATTACH_MAX = 10
ATTACH_TTL = 30 * 60


def out(ok, data=None, error=None):
    env = {"success": ok}
    if ok:
        env["data"] = data if data is not None else {}
    else:
        env["error"] = error
    print(json.dumps(env, ensure_ascii=False))


@contextmanager
def locked():
    os.makedirs(DATA_DIR, exist_ok=True)
    with open(LOCK, "a+") as fh:
        try:
            import fcntl
            fcntl.flock(fh, fcntl.LOCK_EX)
        except ImportError:  # Windows — local runs only
            pass
        yield


def load():
    try:
        with open(STORE, encoding="utf-8") as fh:
            return json.load(fh)
    except (FileNotFoundError, json.JSONDecodeError):
        return []


def save(rows):
    now = time.time()
    rows = [r for r in rows if r["status"] in ("waiting", "processing") or now - r.get("updatedAt", now) < KEEP_SECS]
    tmp = STORE + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(rows, fh, ensure_ascii=False)
    os.replace(tmp, STORE)


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t)) if t else None


def lease_over(r, now):
    return r["status"] == "processing" and r.get("leaseUntil", 0) < now


def takeable(r, now):
    return (r["status"] == "waiting" or lease_over(r, now)) and r.get("takes", 0) < MAX_TAKES


def settle(rows, now):
    """A request whose lease ran out after the last allowed take is given up. Returns those."""
    given_up = []
    for r in rows:
        if lease_over(r, now) and r.get("takes", 0) >= MAX_TAKES:
            r["status"] = "failed"
            r["error"] = f"not delivered after {MAX_TAKES} takes"
            r["updatedAt"] = now
            given_up.append(r)
    return given_up


def view(r, full=False):
    v = {
        "id": r["id"],
        "type": r["type"],
        "status": r["status"],
        "prompt": r["prompt"],
        "createdAt": iso(r.get("createdAt")),
    }
    if r.get("options"):
        v["options"] = r["options"]
    if r["status"] == "processing":
        v["leaseUntil"] = iso(r.get("leaseUntil"))
    if r.get("error"):
        v["error"] = r["error"]
    if r.get("media"):
        v["url"] = r["media"].get("url")
    if full and r.get("media"):
        m = dict(r["media"])
        m["filenameHint"] = f"muse-{r['id']}"
        v["media"] = m
    return v


def new_row(kind, prompt, options, now):
    rid = "r" + time.strftime("%Y%m%d%H%M%S", time.gmtime(now)) + secrets.token_hex(2)
    row = {"id": rid, "type": kind, "prompt": prompt, "status": "waiting", "takes": 0,
           "createdAt": now, "updatedAt": now}
    if options:
        row["options"] = options
    return row


def held(row):
    """The place Firebat holds for this request's file, so whatever shows it can say "being made"."""
    kind = row["type"]
    return {
        "slot": row["id"],
        "contentType": HELD_TYPE[kind],
        "waitSec": MAX_TAKES * LEASE_SECS[kind],
        "name": f"muse-{row['id']}",
    }


def queue(new_rows):
    with locked():
        rows = load()
        rows.extend(new_rows)
        save(rows)


HELD_NEXT = ("Muse takes it within about a minute. media.url is where the file will be: shown in the chat, "
             "it reads as being made and turns into the file when Muse delivers it.")


def act_request(inp):
    kind = inp.get("type")
    prompt = (inp.get("prompt") or "").strip()
    if kind not in LEASE_SECS:
        return out(False, error="type must be image or video")
    if not prompt:
        return out(False, error="prompt is required — say what the image or video should show")
    options = inp["options"] if isinstance(inp.get("options"), dict) else None
    row = new_row(kind, prompt, options, time.time())
    queue([row])
    out(True, {"id": row["id"], "status": "waiting", "next": HELD_NEXT, "_mediaPending": [held(row)]})


def reference_url(ref):
    """The address of a reference picture: its url, or the media store's file for its slug."""
    url = (ref.get("url") or "").strip()
    if url:
        return url
    slug = (ref.get("slug") or "").strip()
    if not slug or not all(c.isalnum() or c in "-_." for c in slug) or ".." in slug:
        return None
    try:
        with open(os.path.join("user", "media", slug + ".meta.json"), encoding="utf-8") as f:
            ext = json.load(f).get("ext")
    except (OSError, ValueError):
        return None
    return f"/user/media/{slug}.{ext}" if ext else None


def act_imagine(inp):
    """image_gen's call, when Muse comes first in Firebat's image-generation order."""
    call = inp.get("call") if isinstance(inp.get("call"), dict) else {}
    prompt = (call.get("prompt") or "").strip()
    if not prompt:
        return out(False, error="call.prompt is required")
    try:
        count = int(call.get("count") or 1)
    except (TypeError, ValueError):
        count = 1
    count = max(1, min(MAX_SET, count))
    options = {}
    if call.get("aspectRatio"):
        options["ratio"] = str(call["aspectRatio"])
    elif call.get("size") and call["size"] != "auto":
        options["size"] = str(call["size"])
    ref = call.get("referenceImage")
    if isinstance(ref, dict) and any(ref.get(k) for k in ("url", "slug", "base64")):
        url = reference_url(ref)
        if not url:
            # Muse fetches the picture by address. Without one the call goes back to image_gen,
            # which takes inline bytes, rather than being made without its reference.
            return out(False, error="referenceImage has no address Muse can fetch — give its url or a media-store slug (inline base64 is not carried)")
        options["reference"] = {"url": url}
    now = time.time()
    new_rows = []
    for i in range(count):
        o = dict(options)
        if count > 1:
            # One set: the pictures belong together (one character across sheets, say).
            o["set"] = {"part": i + 1, "of": count}
        new_rows.append(new_row("image", prompt, o or None, now))
    queue(new_rows)
    out(True, {
        "ids": [r["id"] for r in new_rows],
        "status": "waiting",
        "_mediaPending": [held(r) for r in new_rows],
    })


def act_get(inp):
    rid = (inp.get("id") or "").strip()
    rows = load()
    r = next((x for x in rows if x["id"] == rid), None)
    if not r:
        msgs = load_talk()["messages"]
        said = next((x for x in msgs if x["id"] == rid and x["who"] == "owner"), None)
        if said:
            return out(True, asked(said, msgs))
        return out(False, error=f"no request or message {rid!r} — recent lists the latest requests, thread the conversation")
    # data.media makes Firebat show the file (image or video) as a card in the answer.
    out(True, view(r, full=True))


def act_recent(inp):
    limit = max(1, min(int(inp.get("limit") or 10), 20))
    rows = sorted(load(), key=lambda x: x.get("createdAt", 0), reverse=True)[:limit]
    out(True, {"requests": [view(r) for r in rows]})


def act_list(inp):
    limit = max(1, min(int(inp.get("limit") or 1), 20))
    now = time.time()
    taken = []
    with locked():
        rows = load()
        given_up = settle(rows, now)
        for r in sorted(rows, key=lambda x: x.get("createdAt", 0)):
            if len(taken) >= limit:
                break
            if not takeable(r, now):
                continue
            r["status"] = "processing"
            r["takes"] = r.get("takes", 0) + 1
            r["leaseUntil"] = now + LEASE_SECS[r["type"]]
            r["updatedAt"] = now
            r.pop("error", None)
            taken.append(r)
        save(rows)
    out(True, {
        "requests": [view(r) for r in taken],
        # The framework signs one upload address per request and returns it as uploadUrls[id].
        "_uploadSlots": [{"slot": r["id"], "ttlSec": LEASE_SECS[r["type"]]} for r in taken],
        "_mediaFailed": [{"slot": r["id"], "error": r["error"]} for r in given_up],
    })


def act_fail(inp):
    rid = (inp.get("id") or "").strip()
    reason = (inp.get("error") or "").strip() or "no reason given"
    if rid.startswith("m"):
        return fail_message(rid, reason[:500])
    with locked():
        rows = load()
        r = next((x for x in rows if x["id"] == rid), None)
        if not r:
            return out(False, error=f"no request {rid!r}")
        if r["status"] == "done":
            return out(True, {"id": rid, "status": "done", "note": "already delivered — nothing changed"})
        r["status"] = "failed"
        r["error"] = reason[:500]
        r["updatedAt"] = time.time()
        save(rows)
    out(True, {"id": rid, "status": "failed", "_mediaFailed": [{"slot": rid, "error": reason[:500]}]})


def act_uploaded(inp):
    rid = (inp.get("slot") or "").strip()
    media = inp.get("media") or {}
    if not rid or not media.get("url"):
        return out(False, error="slot and media.url are required")
    if TALK_SLOT.match(rid):
        return talk_uploaded(rid, media)
    if ATTACH_SLOT.match(rid):
        # An owner attachment: the file is in the media store; say carries its address.
        return out(True, {"slot": rid, "status": "uploaded", "url": media.get("url")})
    now = time.time()
    with locked():
        rows = load()
        r = next((x for x in rows if x["id"] == rid), None)
        if not r:
            # A file for a request this store no longer holds — keep the file's record anyway.
            r = {"id": rid, "type": "video" if str(media.get("contentType", "")).startswith("video/") else "image",
                 "prompt": "", "takes": 0, "createdAt": now}
            rows.append(r)
        r["status"] = "done"
        r["media"] = {k: media.get(k) for k in ("url", "slug", "bytes", "contentType")}
        r["updatedAt"] = now
        r.pop("error", None)
        r.pop("leaseUntil", None)
        save(rows)
    out(True, {"id": rid, "status": "done", "url": media.get("url")})


def load_talk():
    try:
        with open(TALK, encoding="utf-8") as fh:
            t = json.load(fh)
        if isinstance(t, dict):
            return {"messages": t.get("messages") or [], "uploads": t.get("uploads") or {}, "clearedAt": t.get("clearedAt")}
    except (FileNotFoundError, json.JSONDecodeError):
        pass
    return {"messages": [], "uploads": {}, "clearedAt": None}


def save_talk(t):
    msgs = t["messages"][-TALK_KEEP:]
    keep = {m["id"] for m in msgs}
    uploads = {k: v for k, v in t["uploads"].items() if TALK_SLOT.match(k).group(1) in keep}
    tmp = TALK + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump({"messages": msgs, "uploads": uploads, "clearedAt": t.get("clearedAt")}, fh, ensure_ascii=False)
    os.replace(tmp, TALK)


def owner_open(m):
    return m["who"] == "owner" and m.get("status") in ("waiting", "processing")


def talk_takeable(m, now):
    if m["who"] != "owner" or m.get("takes", 0) >= MAX_TAKES:
        return False
    return m.get("status") == "waiting" or (m.get("status") == "processing" and m.get("leaseUntil", 0) < now)


def talk_settle(msgs, now):
    for m in msgs:
        if (m["who"] == "owner" and m.get("status") == "processing" and m.get("leaseUntil", 0) < now
                and m.get("takes", 0) >= MAX_TAKES):
            m["status"] = "failed"
            m["error"] = f"not answered after {MAX_TAKES} takes"
            m.pop("leaseUntil", None)


def talk_text(inp):
    return (inp.get("text") or "").strip()[:TALK_MAX_CHARS]


def new_message(who, text, now):
    return {"id": "m" + time.strftime("%Y%m%d%H%M%S", time.gmtime(now)) + secrets.token_hex(2),
            "who": who, "text": text, "at": now}


def file_view(f):
    return {k: f[k] for k in ("url", "name", "contentType") if f.get(k)}


def message_view(m, owner_word="owner", muse_word="muse"):
    text = f"[{m['by']}] {m['text']}" if m.get("by") else m["text"]
    v = {"id": m["id"], "from": owner_word if m["who"] == "owner" else muse_word, "text": text, "at": iso(m["at"])}
    if m.get("by"):
        v["by"] = m["by"]
    if m.get("files"):
        v["files"] = [file_view(f) for f in m["files"]]
    return v


def act_say(inp, by=None):
    """The owner's message from the chat screen; files are media-store files already uploaded."""
    text = talk_text(inp)
    files = []
    for f in inp.get("files") or []:
        url = (f.get("url") or "").strip() if isinstance(f, dict) else ""
        if not url.startswith("/user/media/") and not url.startswith("https://"):
            return out(False, error="files are [{url, name?, contentType?}] with a media-store url")
        files.append({"url": url, "name": (f.get("name") or "").strip()[:200],
                      "contentType": (f.get("contentType") or "").strip()[:100]})
    if not text and not files:
        return out(False, error="text or files is required")
    with locked():
        t = load_talk()
        m = new_message("owner", text, time.time())
        m.update({"status": "waiting", "takes": 0})
        if by:
            m["by"] = by
        if files:
            m["files"] = files
        t["messages"].append(m)
        save_talk(t)
    data = {"id": m["id"]}
    if by:
        data.update({"status": "waiting", "next": f"Muse answers in its own time, usually minutes. get {{id: {m['id']}}} gives the answer."})
    out(True, data)


def act_ask(inp):
    """A message from Firebat's AI, under its own name. It waits and is answered like the owner's."""
    by = " ".join(str(inp.get("by") or "").replace("[", " ").replace("]", " ").split())[:40]
    act_say(inp, by or ASKER)


def asked(m, msgs):
    """One message with every answer Muse gave it — an interim answer and the one after it both count."""
    rows = {r["id"]: r for r in load()}
    v = message_view(m)
    v["status"] = m.get("status", "done")
    if m.get("error"):
        v["error"] = m["error"]
    v["answers"] = []
    for a in msgs:
        if m["id"] in (a.get("to") or []):
            av = message_view(a)
            made = [attachment(rows[rid]) for rid in a.get("requests", []) if rid in rows]
            if made:
                av["attachments"] = made
            v["answers"].append(av)
    return v


ATTACH_NEXT = ("POST each file's bytes to its address in uploadUrls with its own Content-Type; the reply gives the file's url. "
               "Then ask with files: [{url, name}].")


def act_attach(inp):
    """Upload addresses for files that go with a message — the owner's from the chat screen, or the AI's `ask`."""
    try:
        count = max(1, min(int(inp.get("count") or 1), ATTACH_MAX))
    except (TypeError, ValueError):
        count = 1
    base = "a" + time.strftime("%Y%m%d%H%M%S", time.gmtime()) + secrets.token_hex(2)
    slots = [f"{base}-f{i}" for i in range(1, count + 1)]
    out(True, {"slots": slots, "next": ATTACH_NEXT, "_uploadSlots": [{"slot": s, "ttlSec": ATTACH_TTL} for s in slots]})


def attachment(r):
    """A request Muse attached to a reply, as the conversation shows it."""
    a = {"kind": r["type"], "slot": r["id"]}
    if r["status"] == "done" and r.get("media", {}).get("url"):
        a["status"] = "done"
        a["url"] = r["media"]["url"]
        if r["media"].get("contentType"):
            a["contentType"] = r["media"]["contentType"]
    elif r["status"] == "failed":
        a["status"] = "failed"
        a["error"] = r.get("error") or "not made"
    else:
        a["status"] = "making"
    return a


def act_thread(_inp):
    """The conversation as the chat screen draws it: the owner is "me", Muse is "them"."""
    t = load_talk()
    msgs = t["messages"][-THREAD_SHOWN:]
    rows = {r["id"]: r for r in load()}
    shown = []
    making = False
    being_made = []
    for m in msgs:
        v = message_view(m, "me", "them")
        if m["who"] == "owner":
            v["status"] = m.get("status", "done")
            if m.get("error"):
                v["error"] = m["error"]
        elif m.get("to"):
            # Which of the owner's lines this answers — the screen puts the answer under them.
            v["to"] = list(m["to"])
        atts = [attachment(rows[rid]) for rid in m.get("requests", []) if rid in rows]
        if atts:
            v["attachments"] = atts
            making = making or any(a["status"] == "making" for a in atts)
            being_made += [rows[a["slot"]] for a in atts if a["status"] == "making"]
        shown.append(v)
    # Waiting = something is still to come: an answer, or a file Muse is making.
    data = {"messages": shown, "waiting": any(owner_open(m) for m in msgs) or making}
    # A file being made already has its place, held when it was requested; holding it again answers
    # with that place (data.pendingMedia), so the screen shows the file's own card while it is made.
    if being_made:
        data["_mediaPending"] = [held(r) for r in being_made]
    out(True, data)


INBOX_NEXT = ("Answer each with answer {to: [its id], text (markdown), files?: [{slot, name}], requests?: [ids]}. "
              "For a file, upload it to one of the message's uploadSlots (data.uploadUrls[slot]) first, then name "
              "that slot in files. For a picture or video you make, file it with request {type, prompt} and put its "
              "id in requests — the conversation shows it being made, and you deliver it the usual way (list → upload). "
              f"Could not answer: fail {{id, error}}. A message you took comes back after {TALK_LEASE // 60} minutes "
              "unanswered; for longer work leave an interim answer first and answer the same id again.")


def act_clear(_inp):
    """The owner empties the conversation from the chat screen. Files stay in the media store."""
    with locked():
        n = len(load_talk()["messages"])
        save_talk({"messages": [], "uploads": {}, "clearedAt": time.time()})
    out(True, {"cleared": n})


def act_inbox(inp):
    try:
        limit = max(1, min(int(inp.get("limit") or 5), 20))
    except (TypeError, ValueError):
        limit = 5
    now = time.time()
    taken = []
    with locked():
        t = load_talk()
        talk_settle(t["messages"], now)
        for m in t["messages"]:
            if len(taken) >= limit:
                break
            if not talk_takeable(m, now):
                continue
            m["status"] = "processing"
            m["takes"] = m.get("takes", 0) + 1
            m["leaseUntil"] = now + TALK_LEASE
            taken.append(m)
        save_talk(t)
    data = {
        "messages": [dict(message_view(m), uploadSlots=[f"{m['id']}-f{i}" for i in range(1, SLOTS_PER_MESSAGE + 1)])
                     for m in taken],
        "_uploadSlots": [{"slot": f"{m['id']}-f{i}", "ttlSec": SLOT_TTL}
                         for m in taken for i in range(1, SLOTS_PER_MESSAGE + 1)],
    }
    # Muse keeps the conversation in a log of its own; the owner emptying this one shows there too.
    if t["clearedAt"]:
        data["clearedAt"] = iso(t["clearedAt"])
    if taken:
        data["next"] = INBOX_NEXT
    out(True, data)


def talk_uploaded(slot, media):
    with locked():
        t = load_talk()
        if TALK_SLOT.match(slot).group(1) not in {m["id"] for m in t["messages"]}:
            return out(False, error=f"slot {slot} belongs to no message in this conversation")
        t["uploads"][slot] = {k: media.get(k) for k in ("url", "slug", "bytes", "contentType")}
        save_talk(t)
    out(True, {"slot": slot, "status": "uploaded", "url": media.get("url")})


def act_answer(inp):
    text = talk_text(inp)
    to = inp.get("to") or []
    if not isinstance(to, list) or not all(isinstance(x, str) for x in to):
        return out(False, error="to is a list of message ids, as inbox gives them")
    reqs = inp.get("requests") or []
    if not isinstance(reqs, list) or not all(isinstance(x, str) for x in reqs):
        return out(False, error="requests is a list of request ids, as request gives them")
    files_in = inp.get("files") or []
    if not isinstance(files_in, list) or not all(isinstance(f, dict) and isinstance(f.get("slot"), str) for f in files_in):
        return out(False, error="files is a list of {slot, name?} — slots from the message's uploadSlots")
    if not text and not files_in and not reqs:
        return out(False, error="text, files or requests is required")
    with locked():
        unknown = [x for x in reqs if x not in {r["id"] for r in load()}]
        if unknown:
            return out(False, error=f"no request {', '.join(unknown)} — file it with request first")
        t = load_talk()
        owners = {m["id"]: m for m in t["messages"] if m["who"] == "owner"}
        missing = [x for x in to if x not in owners]
        if missing:
            return out(False, error=f"no owner message {', '.join(missing)} — the owner may have cleared "
                                    "the conversation; inbox lists the open ones")
        files = []
        for f in files_in:
            up = t["uploads"].get(f["slot"])
            if not up:
                return out(False, error=f"slot {f['slot']} has no file yet — upload to data.uploadUrls[{f['slot']}] first")
            name = (f.get("name") or "").strip()[:200] or up["url"].rsplit("/", 1)[-1]
            files.append({"url": up["url"], "name": name, "contentType": up.get("contentType") or "", "slot": f["slot"]})
        for x in to:
            owners[x]["status"] = "done"
            owners[x].pop("leaseUntil", None)
            owners[x].pop("error", None)
        m = new_message("muse", text, time.time())
        if to:
            m["to"] = to
        if files:
            m["files"] = files
        if reqs:
            m["requests"] = reqs
        t["messages"].append(m)
        save_talk(t)
        left = sum(1 for x in t["messages"] if owner_open(x))
    out(True, {"id": m["id"], "open": left})


def fail_message(mid, reason):
    with locked():
        t = load_talk()
        m = next((x for x in t["messages"] if x["id"] == mid and x["who"] == "owner"), None)
        if not m:
            return out(False, error=f"no owner message {mid!r}")
        if m.get("status") == "done":
            return out(True, {"id": mid, "status": "done", "note": "already answered — nothing changed"})
        m["status"] = "failed"
        m["error"] = reason
        m.pop("leaseUntil", None)
        save_talk(t)
    out(True, {"id": mid, "status": "failed"})


def act_status(_inp):
    now = time.time()
    rows = load()
    # Given-up requests are closed by the next list; until then they are simply not counted.
    requests = sum(1 for r in rows if takeable(r, now))
    messages = sum(1 for m in load_talk()["messages"] if talk_takeable(m, now))
    # Public: the counts and nothing else. pending = both, so one watcher wakes for either.
    out(True, {"pending": requests + messages, "requests": requests, "messages": messages})


ACTIONS = {
    "request": act_request,
    "imagine": act_imagine,
    "get": act_get,
    "recent": act_recent,
    "list": act_list,
    "fail": act_fail,
    "uploaded": act_uploaded,
    "status": act_status,
    "say": act_say,
    "ask": act_ask,
    "attach": act_attach,
    "thread": act_thread,
    "clear": act_clear,
    "inbox": act_inbox,
    "answer": act_answer,
}


def main():
    raw = sys.stdin.read()
    try:
        inp = (json.loads(raw) if raw.strip() else {}).get("data") or {}
    except json.JSONDecodeError:
        return out(False, error="input is not JSON")
    fn = ACTIONS.get(inp.get("action"))
    if not fn:
        return out(False, error="action must be one of: " + ", ".join(ACTIONS))
    fn(inp)


main()

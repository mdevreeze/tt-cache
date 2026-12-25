"""The S3 half of mock-blob.py: checks Signature Version 4 (presigned URLs and the Authorization header of the SDKs) with its own code, not
tt-cache's signer, and answers the S3 requests the caches send.  Keys: AKIARO and AKIAST may read and list, AKIARW may also write; AKIAST
and AKIARW are session keys and need their token.  With MOCK_R2=1 it refuses what Cloudflare R2 refuses or does not document: a region other
than auto, presigned POSTs, upload checksums, parts of unequal size.  Log lines and /__ctl switches are those of the Azure half (`sp=` is what the key may do)."""
import hashlib, hmac, os, re, time, urllib.parse as up, uuid
from datetime import datetime, timezone

KEYS = {"AKIARO": ("dummyro+/secret", "", "rl"), "AKIAST": ("dummyst+/secret", "dummy/token+st==", "rl"),
        "AKIARW": ("dummyrw+/secret", "dummy/token+rw==", "racwl")}
R2 = os.environ.get("MOCK_R2") == "1"
uploads = {}                                                    # upload id -> (key, metadata, {part number: bytes})


def _mac(key, *parts):
    for p in parts:
        key = hmac.new(key, p.encode(), hashlib.sha256).digest()
    return key


def is_s3(h):
    return "X-Amz-Algorithm=" in h.path or (h.headers.get("Authorization") or "").startswith("AWS4-HMAC-SHA256")


def auth(h, m, raw_path, raw_query):
    """-> (what the key may do, "") or ("", S3 error code)"""
    q = [tuple((p + "=").split("=")[:2]) for p in raw_query.split("&") if p]      # as sent: still percent-encoded
    plain = {up.unquote(k): up.unquote(v) for k, v in q}
    if "X-Amz-Signature" in plain:
        cred, names, sent = plain["X-Amz-Credential"], plain["X-Amz-SignedHeaders"], plain["X-Amz-Signature"]
        stamp, token, payload = plain["X-Amz-Date"], plain.get("X-Amz-Security-Token", ""), "UNSIGNED-PAYLOAD"
        q = [kv for kv in q if kv[0] != "X-Amz-Signature"]
        life = int(plain["X-Amz-Expires"])
    else:
        a = dict(re.findall(r"(Credential|SignedHeaders|Signature)=([^,\s]+)", h.headers["Authorization"]))
        cred, names, sent = a["Credential"], a["SignedHeaders"], a["Signature"]
        stamp, token, payload = h.headers["x-amz-date"], h.headers.get("x-amz-security-token", ""), h.headers["x-amz-content-sha256"]
        life = 900
    kid, day, region, service, _ = cred.split("/")
    if R2 and region not in ("auto", "us-east-1"):
        return "", "SignatureDoesNotMatch"
    if kid not in KEYS:
        return "", "InvalidAccessKeyId"
    secret, want_token, sp = KEYS[kid]
    if token != want_token:
        return "", "InvalidToken"
    if abs(time.time() - datetime.strptime(stamp, "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc).timestamp()) > life:
        return "", "AccessDenied"
    signed = names.split(";")
    if "host" not in signed or any(k.lower().startswith("x-amz-") and k.lower() not in signed for k in h.headers.keys()):
        return "", "AccessDenied"                               # S3: "There were headers present in the request which were not signed"
    canonical = "\n".join([m, raw_path, "&".join(f"{k}={v}" for k, v in sorted(q)),
                           *(f"{n}:{' '.join(h.headers.get(n, '').split())}" for n in signed), "", names, payload])
    scope = "/".join((day, region, service, "aws4_request"))
    text = "\n".join(("AWS4-HMAC-SHA256", stamp, scope, hashlib.sha256(canonical.encode()).hexdigest()))
    if _mac(("AWS4" + secret).encode(), day, region, service, "aws4_request", text).hex() != sent:
        return "", "SignatureDoesNotMatch"
    return sp, ""


def unchunk(body):
    """the SDKs' aws-chunked framing: `<hex size>[;chunk-signature=..]\\r\\n<data>\\r\\n` ... `0\\r\\n<trailers>`"""
    out = b""
    while body:
        head, _, body = body.partition(b"\r\n")
        n = int(head.split(b";")[0], 16)
        if not n:
            break
        out, body = out + body[:n], body[n + 2:]
    return out


def etag(data):
    return f'"{hashlib.md5(data).hexdigest()}"'


def handle(h, m, u, body, blobs, commits, ctl, lock, log):
    t0, q = time.time(), dict(up.parse_qsl(u.query, keep_blank_values=True))
    sp, err = auth(h, m, u.path, u.query)
    key = up.unquote(u.path).strip("/").partition("/")[2]
    part = q.get("partNumber", "")
    if "aws-chunked" in (h.headers.get("Content-Encoding") or "") or "STREAMING-" in (h.headers.get("x-amz-content-sha256") or ""):
        body = unchunk(body)
    comp = "list" if "list-type" in q else "block" if part else "blocklist" if m == "POST" and "uploadId" in q else ""
    bid = f"{q['uploadId']}-{int(part):023d}" if part else ""
    log.write(f"{m} {up.unquote(u.path)} sp={sp} {comp} bid={bid} len={len(body)} range={h.headers.get('Range', '')}\n")

    def fail(code, name):
        return h._r(code, f"<?xml version=\"1.0\"?>\n<Error><Code>{name}</Code></Error>".encode())
    if err:
        return fail(403, err)
    if R2 and ("X-Amz-Signature=" in u.query and m == "POST" or "TRAILER" in (h.headers.get("x-amz-content-sha256") or "")
               or any(k.lower().startswith(("x-amz-checksum-", "x-amz-sdk-checksum-")) for k in h.headers.keys() if m != "GET")):
        return fail(501, "NotImplemented")
    if ("l" if comp == "list" else "r" if m in ("GET", "HEAD") else "w") not in sp:
        return fail(403, "AccessDenied")
    if comp == "list":
        return h._r(200, b"<ListBucketResult/>")
    if m == "GET" and h.headers.get("Range"):
        with lock:
            if ctl["fail_range"]:
                ctl["fail_range"] -= 1
                return fail(500, "InternalError")
    if m == "PUT":                                              # before the delay: a stale delayed request must not use it up
        with lock:
            if ctl["busy"]:
                ctl["busy"] -= 1
                return fail(429, "TooManyRequests")
    if m in ("GET", "PUT") and ctl["slow"]:
        time.sleep(ctl["slow"])
    if m == "HEAD" and ctl["slow_head"]:
        time.sleep(ctl["slow_head"])
    meta = {k.lower(): v for k, v in h.headers.items() if k.lower().startswith("x-amz-meta-")}
    with lock:
        if m == "POST" and "uploads" in q:
            uid = f"{uuid.uuid4()}"
            uploads[uid] = (key, meta, {})
            return h._r(200, f"<InitiateMultipartUploadResult><Key>{key}</Key><UploadId>{uid}</UploadId></InitiateMultipartUploadResult>".encode())
        if "uploadId" in q:
            up_ = uploads.get(q["uploadId"])
            if not up_ or up_[0] != key:
                return fail(404, "NoSuchUpload")
            if part:
                up_[2][int(part)] = body
                log.write(f"BLK writer={q['uploadId']} t0={t0:.3f} t1={time.time():.3f}\n")
                return h._r(200, b"", {"ETag": etag(body)})
            if m == "DELETE":
                del uploads[q["uploadId"]]
                return h._r(204, None)
            if h.headers.get("If-None-Match") == "*" and key in blobs:
                if ctl["late_error"]:                           # S3 may have sent its 200 before it knew
                    return h._r(200, b"<?xml version=\"1.0\"?>\n<Error><Code>PreconditionFailed</Code></Error>")
                return fail(412, "PreconditionFailed")
            want = [(int(re.search(rb"<PartNumber>(\d+)<", p)[1]), re.search(rb"<ETag>([^<]*)<", p)[1].decode().replace("&quot;", '"'))
                    for p in re.findall(rb"<Part>.*?</Part>", body, re.S)]
            if not want or want != sorted(want) or any(n not in up_[2] or etag(up_[2][n]).strip('"') != e.strip('"') for n, e in want):
                return fail(400, "InvalidPart")
            if any(len(up_[2][n]) < 5 << 20 for n, _ in want[:-1]):
                return fail(400, "EntityTooSmall")
            if R2 and len({len(up_[2][n]) for n, _ in want[:-1]}) > 1:
                return fail(400, "InvalidPart")
            if ctl["late_error"]:
                return h._r(200, b"<?xml version=\"1.0\"?>\n<Error><Code>InternalError</Code></Error>")
            blobs[key] = (b"".join(up_[2][n] for n, _ in want), up_[1])
            commits[key] = [f"{q['uploadId']}-{n}" for n, _ in want]
            del uploads[q["uploadId"]]
            return h._r(200, b"<?xml version=\"1.0\"?>\n<CompleteMultipartUploadResult><ETag>x</ETag></CompleteMultipartUploadResult>")
        if m == "PUT":
            if h.headers.get("If-Match") and key not in blobs:
                return fail(404, "NoSuchKey")
            if h.headers.get("If-None-Match") == "*" and key in blobs:
                return fail(412, "PreconditionFailed")
            blobs[key] = (body, meta)
            return h._r(200, b"", {"ETag": etag(body)})
        if m == "DELETE":
            blobs.pop(key, None)
            return h._r(204, None)
        if m not in ("GET", "HEAD"):
            return fail(405, "MethodNotAllowed")
        if key not in blobs:
            return fail(404, "NoSuchKey")
        data, meta = blobs[key]
    return h._send(m, data, meta, etag(data))

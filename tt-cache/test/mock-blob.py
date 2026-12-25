#!/usr/bin/env python3
"""Minimal Azure Blob and S3 (mock_s3.py) mock for tt-cache e2e tests (no network, no real storage). Usage: mock-blob.py <port> <logfile>
Enforces SAS 'sp' (r/w/l), If-None-Match:*, If-Match, Range, block lists (Uncommitted/Latest, fixed-length ids).
Control: GET /__ctl?fail_range=1 (next ranged GET -> 500) | slow=<s> (delay every blob GET/PUT) | slow_head=<s> |
stall_body=<s> (a full GET sends its headers and half the body, then stalls <s>) | reset=1 |
busy=<n> (S3: the next n PUTs -> 429) | late_error=1 (S3: a multipart commit answers 200 with an error in the body) ; GET /__stat -> blob names ; /__uploads -> open S3 uploads"""
import sys, json, base64, threading, time, urllib.parse as up
sys.dont_write_bytecode = True
import mock_s3
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
blobs, blocks, commits, ctl, lock = {}, {}, {}, {"fail_range": 0, "slow": 0.0, "slow_head": 0.0, "stall_body": 0.0, "late_error": 0, "busy": 0}, threading.Lock()
log = open(sys.argv[2], "a", buffering=1)

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def log_message(self, *a): pass
    def _go(self, m):
        u = up.urlparse(self.path); q = dict(up.parse_qsl(u.query, keep_blank_values=True)); p = up.unquote(u.path)
        t0 = time.time(); n = int(self.headers.get("Content-Length") or 0)
        chunked = m in ("PUT", "POST") and "chunked" in (self.headers.get("Transfer-Encoding") or "")
        body = self.rfile.read(n) if n and m in ("PUT", "POST") else self._chunks() if chunked else b""
        if p == "/__ctl":
            with lock:
                if "fail_range" in q: ctl["fail_range"] = int(q["fail_range"])
                if "slow" in q: ctl["slow"] = float(q["slow"])
                if "slow_head" in q: ctl["slow_head"] = float(q["slow_head"])
                if "stall_body" in q: ctl["stall_body"] = float(q["stall_body"])
                if "busy" in q: ctl["busy"] = int(q["busy"])
                if "late_error" in q: ctl["late_error"] = int(q["late_error"])
                if "reset" in q: blobs.clear(); blocks.clear(); commits.clear(); mock_s3.uploads.clear()
            return self._r(200)
        if p == "/__commits": return self._r(200, json.dumps(commits).encode())
        if p == "/__stat": return self._r(200, json.dumps(sorted(blobs)).encode())
        if p == "/__uploads": return self._r(200, json.dumps(sorted(mock_s3.uploads)).encode())
        if mock_s3.is_s3(self): return mock_s3.handle(self, m, u, body, blobs, commits, ctl, lock, log)
        sp = q.get("sp", "")
        log.write(f"{m} {p} sp={sp} {q.get('comp','')} bid={q.get('blockid','')} len={len(body)} range={self.headers.get('Range','')}\n")
        need = "l" if q.get("comp") == "list" else ("w" if m == "PUT" else "r")
        if "sig" not in q or need not in sp: return self._r(403)
        parts = p.strip("/").split("/", 1)
        if q.get("comp") == "list": return self._r(200, b"<EnumerationResults/>")
        if len(parts) < 2: return self._r(404)
        name = parts[1]
        rg0 = self.headers.get("Range")
        if m == "GET" and rg0:
            with lock:
                if ctl["fail_range"]: ctl["fail_range"] -= 1; return self._r(500)
        if m in ("GET", "PUT") and ctl["slow"]: time.sleep(ctl["slow"])
        if m == "HEAD" and ctl["slow_head"]: time.sleep(ctl["slow_head"])
        with lock:
            if m == "PUT" and q.get("comp") == "block":
                blocks.setdefault(name, {})[q["blockid"]] = body
                log.write(f"BLK writer={base64.b64decode(q['blockid'])[:36].decode()} t0={t0:.3f} t1={time.time():.3f}\n"); return self._r(201)
            if m == "PUT" and q.get("comp") == "blocklist":
                if self.headers.get("If-None-Match") == "*" and name in blobs: return self._r(409)
                import re
                ids = re.findall(rb"<(Uncommitted|Latest|Committed)>([^<]*)<", body)
                sdk = "azsdk" in (self.headers.get("User-Agent") or "")  # the turbo sidecar uses the Azure SDK (<Latest>); our own uploader must use <Uncommitted>
                if not ids or (not sdk and any(k != b"Uncommitted" for k, _ in ids)): return self._r(400)
                try: data = b"".join(blocks.get(name, {})[i.decode()] for _, i in ids)
                except KeyError: return self._r(400)
                meta = {k.lower(): v for k, v in self.headers.items() if k.lower().startswith("x-ms-meta-")}
                commits[name] = [i.decode() for _, i in ids]; blobs[name] = (data, meta); return self._r(201)
            if m == "PUT":
                if self.headers.get("If-None-Match") == "*" and name in blobs: return self._r(409)
                meta = {k.lower(): v for k, v in self.headers.items() if k.lower().startswith(("x-ms-meta-", "x-amz-meta-"))}
                blobs[name] = (body, meta); return self._r(201)
            if name not in blobs: return self._r(404)
            data, meta = blobs[name]
        return self._send(m, data, meta, '"%x"' % hash(data))
    def _send(self, m, data, meta, etag):
        h = dict(meta); h["ETag"] = etag
        im = self.headers.get("If-Match")
        if im and im != etag: return self._r(412)
        rg = self.headers.get("Range")
        if rg and m == "GET":
            a, b = rg.split("=")[1].split("-"); a, b = int(a), min(int(b), len(data) - 1)
            h["Content-Range"] = f"bytes {a}-{b}/{len(data)}"
            return self._r(206, data[a:b + 1], h)
        if m == "HEAD": h["Content-Length"] = str(len(data)); return self._r(200, None, h)
        if m == "GET" and ctl["stall_body"] and len(data) > 1:
            self.send_response(200)
            for k, v in h.items(): self.send_header(k, v)
            self.send_header("Content-Length", str(len(data))); self.end_headers()
            self.wfile.write(data[:len(data) // 2]); self.wfile.flush()
            time.sleep(ctl["stall_body"])
            self.wfile.write(data[len(data) // 2:]); return
        return self._r(200, data, h)
    def _chunks(self):
        out = b""
        while n := int(self.rfile.readline().split(b";")[0], 16): out += self.rfile.read(n); self.rfile.readline()
        self.rfile.readline(); return out
    def _r(self, code, body=b"", h=None):
        self.send_response(code)
        for k, v in (h or {}).items(): self.send_header(k, v)
        if body is not None: self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if body and self.command != "HEAD": self.wfile.write(body)
    do_GET = lambda s: s._go("GET"); do_PUT = lambda s: s._go("PUT"); do_HEAD = lambda s: s._go("HEAD")
    do_POST = lambda s: s._go("POST"); do_DELETE = lambda s: s._go("DELETE")
class Server(ThreadingHTTPServer):
    request_queue_size = 64      # a parallel transfer opens 8 connections at once; one that does not fit waits a second
    def handle_error(self, request, client_address):
        # the tests make the server stall until the client gives up: writing to a connection that it closed is no error here
        if not isinstance(sys.exc_info()[1], (BrokenPipeError, ConnectionResetError)): super().handle_error(request, client_address)
Server(("0.0.0.0", int(sys.argv[1])), H).serve_forever()

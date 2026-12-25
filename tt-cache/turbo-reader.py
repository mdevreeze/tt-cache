#!/usr/bin/env python3
"""Read-only Turborepo remote cache on loopback, for machines where the Docker sidecar cannot run (turbo-server.sh starts it).

It answers turbo's lookups from the blobs that CI's sidecar wrote (<container>/turbo/<hash>).  It has no code that writes: an upload
gets 403, and turbo-server.sh never gives it a credential that can write.  The bytes pass through unchanged: turbo checks nothing else either.

Usage: turbo-reader.py <name>, with a JSON object on stdin: {"backend": "azure" or "s3",
"base": "<endpoint>/<container or bucket>", "sas": <credential, as in lib.sh>, "token": ..., "log": <file>,
"owner": <pid or 0>}.  Prints "<port> <pid>" once the port is open and keeps serving in the background, until it is stopped or the
owner is gone.  The credential arrives on stdin, so it is in no command line and no environment, and it is never logged."""
import hmac, http.server, json, os, re, signal, ssl, sys, threading, time, urllib.error, urllib.request

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))        # python3 -I leaves it out
import s3sign

ARTIFACT = re.compile(r"/v8/artifacts/([0-9a-fA-F]{1,128})(?:\?.*)?")
IDLE = 10                                       # seconds without a byte from the storage


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a):             # a credential must not follow a redirect to another host
        return None


def opener():
    ca = os.environ.get("SSL_CERT_FILE") or os.environ.get("CURL_CA_BUNDLE") or None        # what curl uses for the other caches
    return urllib.request.build_opener(NoRedirect, urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=ca)))


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 60
    conf: dict = {}
    storage = None

    def log_message(self, *a):
        pass

    def note(self, what):                       # never a URL: it has the credential
        try:
            with open(self.conf["log"], "a") as f:
                f.write(f"turbo-reader: {what}\n")
        except OSError:
            pass

    def answer(self, code, body=b"{}"):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if self.command in ("PUT", "POST"):     # the request's body is not read
            self.send_header("Connection", "close")
            self.close_connection = True
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def allowed(self):
        if hmac.compare_digest(self.headers.get("Authorization", "").encode(), f"Bearer {self.conf['token']}".encode()):
            return True
        self.answer(401)
        return False

    def do_GET(self):
        if not self.allowed():
            return
        if self.path.partition("?")[0] == "/v8/artifacts/status":
            return self.answer(200, b'{"status":"enabled"}')
        m = ARTIFACT.fullmatch(self.path)
        if not m:
            return self.answer(404)
        url = f"{self.conf['base']}/turbo/{m[1]}"
        if self.conf["backend"] == "s3":
            url = s3sign.presign(self.command, url, s3sign.fields(self.conf["sas"]))        # for this method and this blob only
        else:
            url += f"?{self.conf['sas']}"
        try:
            r = self.storage.open(urllib.request.Request(url, method=self.command), timeout=IDLE)
        except urllib.error.HTTPError as e:
            e.close()
            if e.code != 404:
                self.note(f"{self.command} {m[1]}: storage answered {e.code}")
            return self.answer(404 if e.code == 404 else 502)
        except (OSError, ValueError) as e:
            self.note(f"{self.command} {m[1]}: {type(e).__name__}")
            return self.answer(502)
        with r:
            size = r.headers.get("Content-Length")
            if r.status != 200 or size is None:             # without a length turbo could not tell a cut transfer from a whole one
                self.note(f"{self.command} {m[1]}: unusable answer {r.status}")
                return self.answer(502)
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", size)
            self.end_headers()
            if self.command == "HEAD":
                return
            left = int(size)
            try:
                while left > 0 and (part := r.read(min(left, 1 << 18))):
                    self.wfile.write(part)
                    left -= len(part)
            except (OSError, ValueError) as e:
                self.note(f"GET {m[1]}: {type(e).__name__} with {left} bytes left")
            if left:
                self.close_connection = True                # short of Content-Length: turbo drops it and builds

    do_HEAD = do_GET

    def do_POST(self):                          # turbo's usage events
        if self.allowed():
            self.answer(200 if self.path.partition("?")[0] == "/v8/artifacts/events" else 404)

    def do_PUT(self):
        if self.allowed():
            self.answer(403)


def main():
    conf = json.load(sys.stdin)
    Handler.conf, Handler.storage = conf, opener()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    pid = os.fork()
    if pid:
        print(server.server_address[1], pid, flush=True)
        os._exit(0)
    os.setsid()
    null = os.open(os.devnull, os.O_RDWR)
    for fd in (0, 1, 2):
        os.dup2(null, fd)
    os.closerange(server.fileno() + 1, 256)                 # nothing inherited: a lock or a pipe of tt-cache must not stay open
    os.closerange(3, server.fileno())
    signal.signal(signal.SIGTERM, lambda *a: os._exit(0))
    owner = int(conf.get("owner") or 0)

    def orphaned():
        while True:
            time.sleep(3)
            try:
                os.kill(owner, 0)
            except ProcessLookupError:
                os._exit(0)
            except PermissionError:
                pass
    if owner > 1:
        threading.Thread(target=orphaned, daemon=True).start()
    server.serve_forever()


main()

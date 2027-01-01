"""An HTTP server for the tests that starts at once.  As a program it serves a folder on a free local port, which it prints: serve.py <folder>"""
import functools
import socketserver
import sys
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer


class Server(ThreadingHTTPServer):
    def server_bind(self):
        # Python's own also asks for the name of the address, for which macOS can take many seconds
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


if __name__ == "__main__":
    server = Server(("127.0.0.1", 0), functools.partial(SimpleHTTPRequestHandler, directory=sys.argv[1]))
    print("port", server.server_port, flush=True)
    server.serve_forever()

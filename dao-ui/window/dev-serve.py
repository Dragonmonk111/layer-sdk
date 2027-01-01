#!/usr/bin/env python3
"""dev harness for the Silver Seats window — serves the static SPA and
proxies /api/* to the live dao.junoclaw.xyz api so chain queries resolve
exactly as they will in production. usage: python dev-serve.py [port]"""
import http.server, socketserver, sys, urllib.request, os

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 8899
UPSTREAM = "https://dao.junoclaw.xyz"
os.chdir(os.path.dirname(os.path.abspath(__file__)))

class H(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path.startswith("/api/"):
            try:
                with urllib.request.urlopen(UPSTREAM + self.path, timeout=10) as r:
                    body = r.read()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
            except Exception as e:
                self.send_response(502); self.end_headers()
                self.wfile.write(str(e).encode())
            return
        super().do_GET()
    def log_message(self, *a): pass

class T(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True

with T(("127.0.0.1", PORT), H) as srv:
    print(f"window dev harness - http://127.0.0.1:{PORT}")
    srv.serve_forever()

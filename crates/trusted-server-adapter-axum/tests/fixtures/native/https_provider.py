"""Bounded local HTTPS provider fixture; certificates belong to the test run."""

import http.server
import json
import pathlib
import ssl
import sys

root = pathlib.Path(sys.argv[1])
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(root / "leaf.pem", root / "leaf.key")


def record(name, value):
    with (root / name).open("a", encoding="utf-8") as output:
        output.write(json.dumps(value) + "\n")


class Server(http.server.HTTPServer):
    def get_request(self):
        while True:
            connection, address = super().get_request()
            connection.settimeout(2)
            try:
                return context.wrap_socket(connection, server_side=True), address
            except (ssl.SSLError, TimeoutError) as error:
                record("handshakes.jsonl", {"error": type(error).__name__})
                connection.close()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = []
            length = 0
            while True:
                size = int(self.rfile.readline(128).strip().split(b";")[0], 16)
                if size == 0:
                    while self.rfile.readline(4096).strip():
                        pass
                    break
                length += size
                if length > 65536:
                    self.send_error(413)
                    return
                chunks.append(self.rfile.read(size))
                if self.rfile.read(2) != b"\r\n":
                    self.send_error(400)
                    return
            body = b"".join(chunks)
        else:
            if length > 65536:
                self.send_error(413)
                return
            body = self.rfile.read(length)
        try:
            body = json.loads(body)
        except (ValueError, UnicodeDecodeError):
            self.send_error(400)
            return
        record("requests.jsonl", {"method": "POST", "path": self.path, "body": body})
        if self.path != "/gs/v2/123.json":
            self.send_error(404)
            return
        response = b'{"universal_uid":"0"}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)
        record("responses.jsonl", {"status": 200, "body": json.loads(response)})


server = Server(("127.0.0.1", 0), Handler)
(root / "ready.tmp").write_text(json.dumps({"port": server.server_port}), encoding="utf-8")
(root / "ready.tmp").replace(root / "ready.json")
server.serve_forever(poll_interval=0.05)

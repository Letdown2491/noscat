"""netrig services helper (island.sh services).

  svc.py serve <port> <tag>   an HTTP/1.1 server on 127.0.0.1:<port>: every
                              request gets "<tag> <path> host=<Host>"; a
                              request with Upgrade gets 101, then the
                              connection echoes raw bytes (a stand-in for
                              a WebSocket: the proxy treats any upgrade the
                              same way)
  svc.py get <port> <host> [<origin>]
                              one GET to 127.0.0.1:<port> with that Host
                              (and Origin); prints "<status> <body>", or
                              "<status> location=<url>" for a redirect
  svc.py ws <port> <host>     upgrade, then echo a message; prints "ws ok"
  svc.py hold <port> <host>   upgrade, echo once and print "open", then
                              keep the connection and print "closed" when
                              the other end ends it (or "still open" after
                              90 s)
"""
import socket
import socketserver
import sys


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        while True:
            line = self.rfile.readline()
            if not line:
                return
            path = line.split()[1].decode() if len(line.split()) > 1 else "?"
            host, length, upgrade = "", 0, False
            while True:
                h = self.rfile.readline()
                if h in (b"\r\n", b"\n", b""):
                    break
                k, _, v = h.decode().partition(":")
                k, v = k.strip().lower(), v.strip()
                if k == "host":
                    host = v
                elif k == "content-length":
                    length = int(v)
                elif k == "upgrade":
                    upgrade = True
            self.rfile.read(length)
            if upgrade:
                self.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: echo\r\nConnection: Upgrade\r\n\r\n")
                self.wfile.flush()
                while True:
                    data = self.request.recv(4096)
                    if not data:
                        return
                    self.request.sendall(data)
            body = f"{self.server.tag} {path} host={host}".encode()
            self.wfile.write(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n%s" % (len(body), body))
            self.wfile.flush()


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def read_response(f):
    status = f.readline().decode()
    code = status.split()[1] if len(status.split()) > 1 else "none"
    headers = {}
    while True:
        h = f.readline().decode()
        if h.strip() == "":
            break
        k, _, v = h.partition(":")
        headers[k.strip().lower()] = v.strip()
    body = b""
    if "content-length" in headers:
        body = f.read(int(headers["content-length"]))
    elif code != "101":
        body = f.read()
    return code, headers, body.decode(errors="replace")


def main():
    mode = sys.argv[1]
    port = int(sys.argv[2])
    if mode == "serve":
        # A fourth argument binds another address (a LAN device).
        srv = Server((sys.argv[4] if len(sys.argv) > 4 else "127.0.0.1", port), Handler)
        srv.tag = sys.argv[3]
        srv.serve_forever()
    host = sys.argv[3]
    s = socket.create_connection(("127.0.0.1", port), timeout=20)
    f = s.makefile("rb")
    if mode == "get":
        origin = f"Origin: {sys.argv[4]}\r\n" if len(sys.argv) > 4 else ""
        s.sendall(f"GET /x HTTP/1.1\r\nHost: {host}\r\n{origin}Connection: close\r\n\r\n".encode())
        code, headers, body = read_response(f)
        if code.startswith("3"):
            print(f"{code} location={headers.get('location', '')}")
        else:
            print(f"{code} {' '.join(body.split())[:300]}")
    elif mode == "ws":
        s.sendall(f"GET /ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n".encode())
        code, _, _ = read_response(f)
        if code != "101":
            print(f"ws failed: {code}")
            sys.exit(1)
        s.sendall(b"ping through the mesh")
        got = f.read(len(b"ping through the mesh"))
        print("ws ok" if got == b"ping through the mesh" else f"ws failed: {got!r}")
    elif mode == "hold":
        s.sendall(f"GET /ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n".encode())
        code, _, _ = read_response(f)
        s.sendall(b"hello")
        if code != "101" or f.read(5) != b"hello":
            print(f"hold failed: {code}")
            sys.exit(1)
        print("open", flush=True)
        s.settimeout(90)
        try:
            print("closed" if s.recv(1) == b"" else "data")
        except socket.timeout:
            print("still open")
        except OSError:
            print("closed")


if __name__ == "__main__":
    main()

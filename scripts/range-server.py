#!/usr/bin/env python3
"""Minimal static file server with HTTP Range support.

`python3 -m http.server` does NOT support Range requests; the Phase 9.5
memory fetch (memsnap fetch) needs them. Used by gate9-5-memfetch.sh as
the source store's origin and by tests/memsnap_fetch.rs as the test
origin. stdlib only.

usage: range-server.py <port> <directory> [bind-host]
Port 0 picks an ephemeral port; the bound port is printed on stdout.
"""
import http.server
import os
import re
import sys


class RangeHandler(http.server.SimpleHTTPRequestHandler):
    def send_head(self):
        rng = self.headers.get("Range")
        if not rng:
            return super().send_head()
        m = re.fullmatch(r"bytes=(\d+)-(\d*)", rng)
        path = self.translate_path(self.path)
        if not m or not os.path.isfile(path):
            self.send_error(416 if m else 404)
            return None
        size = os.path.getsize(path)
        start = int(m.group(1))
        end = int(m.group(2)) if m.group(2) else size - 1
        if start > end or end >= size:
            self.send_error(416)
            return None
        f = open(path, "rb")
        f.seek(start)
        self.send_response(206)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.send_header("Content-Length", str(end - start + 1))
        self.end_headers()
        self._range_remaining = end - start + 1
        return f

    def copyfile(self, source, outputfile):
        remaining = getattr(self, "_range_remaining", None)
        if remaining is None:
            return super().copyfile(source, outputfile)
        while remaining > 0:
            chunk = source.read(min(65536, remaining))
            if not chunk:
                break
            outputfile.write(chunk)
            remaining -= len(chunk)
        source.close()

    def log_message(self, fmt, *args):
        # one line per request on stderr: the gate's origin-byte accounting
        sys.stderr.write("ORIGIN_LOG %s\n" % (fmt % args))


if __name__ == "__main__":
    port = int(sys.argv[1])
    directory = sys.argv[2]
    bind = sys.argv[3] if len(sys.argv) > 3 else "127.0.0.1"

    def handler(*a, **k):
        RangeHandler(*a, directory=directory, **k)

    srv = http.server.ThreadingHTTPServer((bind, port), handler)
    print(srv.server_address[1], flush=True)
    srv.serve_forever()

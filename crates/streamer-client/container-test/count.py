"""Passes connections on from port 3001 to the server's 3000, and writes to the file given, for each
request that comes first in one, the seconds since the start and what it asks for: never the room.
To the server they come from 127.0.0.2, which it can block."""

import re
import socket
import sys
import threading
import time

begun = time.monotonic()
log = open(sys.argv[1], "a", buffering=1)


def pass_on(source, to, first=None):
    try:
        while data := source.recv(65536):
            if first:
                method, path = data.split(b" ")[:2]
                kind = re.sub(r"^(/ws/host|/rooms)/.*", r"\1/ROOM", path.decode())
                log.write(f"{time.monotonic() - begun:.1f} {method.decode()} {kind}\n")
                first = None
            to.sendall(data)
    except OSError:
        pass
    for s in (source, to):
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


listener = socket.create_server(("127.0.0.1", 3001))
while True:
    client, _ = listener.accept()
    server = socket.create_connection(("127.0.0.1", 3000), None, ("127.0.0.2", 0))
    threading.Thread(target=pass_on, args=(client, server, True), daemon=True).start()
    threading.Thread(target=pass_on, args=(server, client), daemon=True).start()

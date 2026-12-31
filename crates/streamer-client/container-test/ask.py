"""Asks the panel, as the user that runs this. Says only whether, never what: `link PORT [ADDRESS]`,
`get PORT PATH HOST`, `change PORT TOKEN_FILE`, `order PORT TOKEN_FILE BODY`,
`token PORT TOKEN_FILE`, `many PORT COUNT`, `churn PORT SECONDS`."""

import json
import re
import socket
import sys
import time

what, port, *rest = sys.argv[1:]
port = int(port)


def ask(request, address="127.0.0.1"):
    """The whole answer; what happened instead if there is none."""
    try:
        with socket.create_connection((address, port), timeout=5) as s:
            s.sendall(request.encode())
            answer = b""
            while data := s.recv(65536):
                answer += data
            return answer.decode() or "closed"
    except ConnectionRefusedError:
        return "nobody listens"
    except (ConnectionResetError, BrokenPipeError):
        return "closed"


def get(path, host=None, address="127.0.0.1"):
    host = host or f"127.0.0.1:{port}"
    return ask(f"GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n", address)


def status(answer):
    return answer.split()[1] if answer.startswith("HTTP") else answer


if what == "link":
    answer = get("/api/status", address=rest[0] if rest else "127.0.0.1")
    if status(answer) != "200":
        print(status(answer))
    else:
        print("yes" if json.loads(answer.split("\r\n\r\n")[1]).get("viewerLink") else "no link yet")
elif what == "get":
    answer = get(*rest)
    place = re.search(r"(?mi)^location: (.*?)\r$", answer)
    print(status(answer), *([place[1]] if place else []))
elif what == "token":
    page = get("/")
    with open(rest[0], "w") as f:
        f.write(re.search(r'content="([0-9a-f]{64})"', page)[1])
elif what in ("change", "order"):
    with open(rest[0]) as f:
        token = f.read()
    path = "sound" if what == "change" else "order"
    body = '{"id":"x","what":"sound","on":true}' if what == "change" else rest[1]
    us = f"127.0.0.1:{port}"
    print(status(ask(f"POST /api/{path} HTTP/1.1\r\nHost: {us}\r\nOrigin: http://{us}\r\n"
                     f"X-Panel-Token: {token}\r\nContent-Type: application/json\r\n"
                     f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n{body}")))
elif what == "many":
    print(*sorted({status(get("/api/status")) for _ in range(int(rest[0]))}))
elif what == "churn":
    end = time.monotonic() + float(rest[0])
    answers = set()
    while time.monotonic() < end:
        # One that leaves at once, and one that waits for its answer
        socket.create_connection(("127.0.0.1", port)).close()
        answers.add(status(get("/api/status")))
    print(*sorted(answers))

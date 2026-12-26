"""Ids from pw-dump's output, for inside.sh: `pw-dump | graph.py WHAT`."""

import json
import sys

objects = json.load(sys.stdin)
props = {o["id"]: o.get("info", {}).get("props", {}) for o in objects}
kind = {o["id"]: o["type"].rsplit(":", 1)[1] for o in objects}
clients = {i for i in props if kind[i] == "Client" and props[i].get("application.name") == "Discord"}
own = {i for i in props if kind[i] == "Node" and props[i].get("node.name") == "screensharing-audio"}
discord = {i for i in props if kind[i] == "Node" and props[i].get("client.id") in clients}


def ports(nodes, direction):
    return [i for i in props if kind[i] == "Port" and props[i].get("node.id") in nodes
            and props[i].get("port.direction") == direction]


found = {
    "client": lambda: [props[i]["client.id"] for i in own],
    "own-port": lambda: ports(own, "in")[:1],
    "discord-ports": lambda: ports(discord, "out"),
    "discord-links": lambda: [o["id"] for o in objects if kind[o["id"]] == "Link"
                              and o["info"]["input-node-id"] in own
                              and o["info"]["output-node-id"] in discord],
}[sys.argv[1]]()
print(*found, sep="\n")

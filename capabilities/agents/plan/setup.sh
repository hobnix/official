#!/bin/sh
# The plan of `agents setup` (ADR 0045 A4): reads the request, changes nothing.
read -r _
cat <<'JSON'
{"v":1,"type":"result","ok":true,"data":{"steps":["A network of its own for the task VMs, its rules, a volume for the Claude sign-in and a proxy","Safe to run again"],"confirm":null,"facts":{}}}
JSON

#!/bin/sh
# The plan of `agents image` (ADR 0045 A4): reads the request, changes nothing.
read -r _
cat <<'JSON'
{"v":1,"type":"result","ok":true,"data":{"steps":["A VM is made, the tools and Claude Code are installed in it, and it is saved","This takes a long time and needs the internet"],"confirm":null,"facts":{}}}
JSON

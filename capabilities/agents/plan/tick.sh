#!/bin/sh
# The plan of `agents tick` (ADR 0045 A4): reads the request, changes nothing.
read -r _
cat <<'JSON'
{"v":1,"type":"result","ok":true,"data":{"steps":["Issues marked agent:ready are taken up and each task takes its next step","A running task spends the usage of your Claude account"],"confirm":null,"facts":{}}}
JSON

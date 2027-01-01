#!/bin/sh
# The plan of `agents signin` (ADR 0045 A4): reads the request, changes nothing.
read -r _
cat <<'JSON'
{"v":1,"type":"result","ok":true,"data":{"steps":["A small VM in which you sign in to Claude","Then run on the server: sudo incus exec agent-signin --user 1000 --group 1000 -t -- agents-login","Then stop it: sudo incus stop agent-signin"],"confirm":null,"facts":{}}}
JSON

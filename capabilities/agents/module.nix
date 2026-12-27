# The capability "agents" (a trial, hobnix/core#1374). UNVERIFIED: never evaluated on a server. Only the folder of the state file
# (ADR 0052 A4); the timer comes with the store (hobnix/core#1375). Loaded only while `agents` is in `capabilities` of machine.toml.
{ ... }:

{
  systemd.tmpfiles.rules = [ "d /var/lib/hs/agents 0700 root root -" ];
}

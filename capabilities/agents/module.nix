# The capability "agents" (a trial, hobnix/core#1374). UNVERIFIED: never evaluated on a server. Only the folder of the state file
# (ADR 0052 A4); the timer comes with the adapters (hobnix/core#1376, #1543): until then nothing would run a tick. Loaded only while `agents` is in `capabilities` of machine.toml.
{ ... }:

{
  systemd.tmpfiles.rules = [ "d /var/lib/hs/agents 0700 root root -" ];
}

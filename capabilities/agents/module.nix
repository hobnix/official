# The capability "agents" (a trial, hobnix/core#1374). UNVERIFIED: never evaluated on a server. Only the folder of the state file
# (ADR 0052 A4); the timer comes with the adapters (hobnix/core#1376, #1543): until then nothing would run a tick. Loaded only while `agents` is in `capabilities` of machine.toml.
{ ... }:

{
  systemd.tmpfiles.rules = [ "d /var/lib/hs/agents 0700 root root -" ];
  # The bridge of the task VMs (ADR 0055 V6; the program makes it): the server answers their address requests and nothing else. What a VM
  # may send is held by the rules on its card, which the program checks before every start.
  networking.firewall.interfaces.agentsbr0.allowedUDPPorts = [ 67 ];
}

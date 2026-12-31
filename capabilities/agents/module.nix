# The capability "agents". UNVERIFIED: never evaluated on a server. The folders, the firewall rule and git; no timer yet: the tick is
# run by hand until a task VM image exists (hobnix/core#1376). Loaded only while `agents` is in `capabilities` of machine.toml.
{ pkgs, ... }:

{
  systemd.tmpfiles.rules = [
    "d /var/lib/hs/agents 0700 root root -"
    # where git reads what comes from a task VM, as nobody (ADR 0055 V9); the parent belongs to root
    "d /var/lib/hs-agents-git 0700 nobody nogroup -"
  ];
  environment.systemPackages = [ pkgs.git ];
  # The bridge of the task VMs (ADR 0055 V6; the program makes it): the server answers their address requests and nothing else. What a VM
  # may send is held by the rules on its card, which the program checks before every start.
  networking.firewall.interfaces.agentsbr0.allowedUDPPorts = [ 67 ];
}

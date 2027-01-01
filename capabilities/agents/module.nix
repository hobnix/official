# The capability "agents". The folders, the firewall rule, git and the timer of ADR 0052 A1. Not tested on hardware yet.
# Loaded only while `agents` is in `capabilities` of machine.toml.
{ pkgs, ... }:

{
  systemd.tmpfiles.rules = [
    "d /var/lib/hs/agents 0700 root root -"
    # where git reads what comes from a task VM, as nobody (ADR 0055 V9); the parent belongs to root
    "d /var/lib/hs-agents-git 0700 nobody nogroup -"
  ];
  environment.systemPackages = [ pkgs.git ];
  # One run every two minutes, never two at once (a oneshot unit is not started while it runs). It is not a job (A2) and writes no
  # audit line: nobody asked for it, and what it does to a task is in the task's history and events. The unit starts nothing while
  # `automatic` is off: `hs ext agents set automatic on` makes the marker file.
  systemd.services.hs-agents-tick = {
    description = "Hobnix Agents: look at every task once";
    unitConfig.ConditionPathExists = "/var/lib/hs/agents/automatic";
    # a rebuild does not cut a run off
    restartIfChanged = false;
    path = [ "/run/current-system/sw" ];
    environment = {
      HOME = "/root";
      HS_CALLER = "timer";
      HS_AUDIT_OFF = "1";
    };
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "/run/current-system/sw/bin/hs ext agents tick auto";
    };
  };
  systemd.timers.hs-agents-tick = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnBootSec = "5min";
      OnUnitInactiveSec = "2min";
      OnActiveSec = "2min";
    };
  };
  # The bridge of the task VMs (ADR 0055 V6; the program makes it): the server answers their address requests and nothing else. What a VM
  # may send is held by the rules on its card, which the program checks before every start.
  networking.firewall.interfaces.agentsbr0.allowedUDPPorts = [ 67 ];
}

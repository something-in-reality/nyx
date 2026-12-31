# Serves the store of a NixOS machine with nyx in place of the daemon of Nix, unless `nix.daemon.enable` is set.
#
# The settings are those of `nix.settings`.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  nyx = lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
  socket = "/nix/var/nix/daemon-socket";
in
{
  nix.daemon.enable = lib.mkDefault false;

  # A setting that nyx does not have would be an error for each connection.
  system.preSwitchChecks.nyx = lib.mkIf (!config.nix.daemon.enable) ''
    NIX_CONF_DIR=$1/etc/nix ${nyx} config show > /dev/null
  '';

  systemd = lib.mkIf (!config.nix.daemon.enable) {
    # systemd keeps the socket while the service is replaced, so that no client is refused.
    sockets.nix-daemon = {
      description = "Socket of the daemon for the store";
      wantedBy = [ "sockets.target" ];
      unitConfig = {
        RequiresMountsFor = "/nix/store";
        ConditionPathIsReadWrite = socket;
      };
      socketConfig.ListenStream = "${socket}/socket";
    };

    services.nix-daemon = {
      description = "Daemon for the store";
      unitConfig.RequiresMountsFor = "/nix/store /nix/var";
      # Each client has a process of its own, which goes on when this one is replaced.
      stopIfChanged = false;
      serviceConfig = {
        ExecStart = "${nyx} daemon";
        KillMode = "process";
        LimitNOFILE = 1048576;
        TasksMax = 1048576;
        # A builder that takes too much memory ends alone.
        OOMPolicy = "continue";
      };
    };

    tmpfiles.settings.nyx = {
      ${socket}.d.mode = "0755";
      "/nix/var/nix/builds".d = {
        mode = "0755";
        age = "7d";
      };
    };
  };
}

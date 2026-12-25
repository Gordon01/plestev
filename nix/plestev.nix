{ self, ... }:
{
  perSystem =
    { pkgs, ... }:
    let
      package = pkgs.rustPlatform.buildRustPackage {
        pname = "plestev";
        version = "0.1.0";
        src = self;
        cargoLock.lockFile = "${self}/Cargo.lock";
        cargoBuildFlags = [
          "-p"
          "plestev"
        ];
        cargoTestFlags = [ "--workspace" ];
        meta = {
          description = "Simulation-only local water mixer service";
          license = pkgs.lib.licenses.mit;
          mainProgram = "plestev";
          platforms = pkgs.lib.platforms.unix;
        };
      };
    in
    {
      packages.default = package;
      packages.plestev = package;
    };

  flake.nixosModules.plestev =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    let
      inherit (lib)
        mkEnableOption
        mkIf
        mkOption
        optionalAttrs
        types
        ;
      cfg = config.services.plestev;
      package = self.packages.${pkgs.system}.plestev;
    in
    {
      options.services.plestev = {
        enable = mkEnableOption "the Plestev simulation-only mixer service";
        package = mkOption {
          type = types.package;
          default = package;
          description = "Plestev package to run.";
        };
        configFile = mkOption {
          type = types.str;
          default = "/etc/plestev/config.toml";
          description = "Path to the TOML configuration file.";
        };
        environmentFile = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "Optional systemd environment file for MQTT credentials.";
        };
      };

      config = mkIf cfg.enable {
        users.groups.plestev = { };
        users.users.plestev = {
          description = "Plestev service user";
          isSystemUser = true;
          group = "plestev";
        };

        systemd.services.plestev = {
          description = "Plestev simulation-only water mixer";
          wantedBy = [ "multi-user.target" ];
          wants = [ "network-online.target" ];
          after = [ "network-online.target" ];
          serviceConfig = {
            Type = "simple";
            User = "plestev";
            Group = "plestev";
            ExecStart = ''${cfg.package}/bin/plestev --config "${cfg.configFile}" --simulate --state-dir /var/lib/plestev'';
            StateDirectory = "plestev";
            StateDirectoryMode = "0700";
            Restart = "on-failure";
            RestartSec = "5s";
            TimeoutStopSec = "5s";
            UMask = "0077";
            NoNewPrivileges = true;
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateTmp = true;
            PrivateDevices = true;
            CapabilityBoundingSet = "";
            AmbientCapabilities = "";
            RestrictAddressFamilies = [
              "AF_UNIX"
              "AF_INET"
              "AF_INET6"
            ];
            LockPersonality = true;
            MemoryDenyWriteExecute = true;
            ProtectKernelTunables = true;
            ProtectKernelModules = true;
            ProtectControlGroups = true;
            RestrictSUIDSGID = true;
            SystemCallArchitectures = "native";
          }
          // optionalAttrs (cfg.environmentFile != null) {
            EnvironmentFile = cfg.environmentFile;
          };
        };
      };
    };
}

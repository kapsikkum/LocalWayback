{ config
, lib
, pkgs
, utils
, ...
}:

let
  cfg = config.services.localwayback;

  toml = pkgs.formats.toml { };

  configPath =
    if cfg.configFile != null then toString cfg.configFile else "/etc/localwayback/config.toml";

  defaults = {
    server = {
      bind = "${cfg.listenAddress}:${toString cfg.port}";
    }
    // lib.optionalAttrs (cfg.baseUrl != null) {
      base_url = cfg.baseUrl;
    };

    database.url = cfg.databaseUrl;

    storage = {
      data_dir = cfg.dataDir;
      tiers = [
        {
          name = "hot";
          backend = "local";
          role = "hot";
          priority = 10;
          root = "${cfg.dataDir}/hot";
        }
      ];
    };

    auth.enabled = true;
  };

  generatedConfig = toml.generate "localwayback-config.toml" (
    lib.recursiveUpdate defaults cfg.settings
  );

  runtimePackages = [
    pkgs.git
    pkgs.ffmpeg-headless
    pkgs.poppler-utils
  ] ++ cfg.extraPackages;
in
{
  options.services.localwayback = {
    enable = lib.mkEnableOption "LocalWayback archive and Wayback Machine";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { src = ../.; };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { src = ../.; }";
      description = ''
        The LocalWayback package to run.
      '';
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "localwayback";
      description = ''
        User account the service runs as. It is created as a system user when
        it does not already exist.
      '';
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "localwayback";
      description = ''
        Group the service runs as. It is created as a system group when it does
        not already exist.
      '';
    };

    dataDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/localwayback";
      description = ''
        Directory holding blobs, previews and local tier roots. The database
        lives in PostgreSQL unless you set a SQLite `databaseUrl`.

        The systemd unit runs with `ProtectSystem = "strict"`, so this path must
        stay writable by the service user. If you override `settings.storage.tiers`,
        keep every local tier `root` under this directory — the sandbox only
        grants write access to `dataDir`.
      '';
    };

    databaseUrl = lib.mkOption {
      type = lib.types.str;
      default = "postgresql:///?host=/run/postgresql&user=${cfg.databaseUser}&dbname=${cfg.databaseName}";
      example = "postgres://localwayback:secret@db.example.com/localwayback";
      description = ''
        Database URL. PostgreSQL is the default. Set a `sqlite://` URL only for
        a single-node install, and set `createDatabase = false` when using an
        external PostgreSQL server.
      '';
    };

    databaseName = lib.mkOption {
      type = lib.types.str;
      default = "localwayback";
      description = "Database created when `createDatabase` is true.";
    };

    databaseUser = lib.mkOption {
      type = lib.types.str;
      default = cfg.user;
      description = "PostgreSQL role created when `createDatabase` is true.";
    };

    createDatabase = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Enable the local PostgreSQL service and ensure the database and role
        exist. Disable this when `databaseUrl` points at an external server.
      '';
    };

    role = lib.mkOption {
      type = lib.types.enum [ "web" "worker" "all" ];
      default = "all";
      description = ''
        Process role. Use `web` on HTTP nodes and `worker` on job/scheduler
        nodes when several machines share one PostgreSQL database.
      '';
    };

    listenAddress = lib.mkOption {
      type = lib.types.str;
      default = "127.0.0.1";
      description = ''
        Address the HTTP server binds to. Anything other than `127.0.0.1`
        requires `baseUrl` to be set.
      '';
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 8420;
      description = ''
        TCP port the HTTP server listens on.
      '';
    };

    baseUrl = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "https://archive.example.com";
      description = ''
        Public origin used in links, cookies, OAI/Memento URLs and the Memento
        `Link` headers. Required when the service listens on anything other than
        `127.0.0.1`, because cookies and absolute URLs must point at the address
        clients actually open.
      '';
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Open `port` in the firewall.
      '';
    };

    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        LW_LOG = "info";
      };
      description = ''
        Extra environment variables passed to the service.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/secrets/localwayback.env";
      description = ''
        File with secrets loaded into the service environment, one
        `KEY=value` per line. Use it for `GIT_TOKEN` and S3 credentials
        (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`) rather than putting them
        in `settings` or on the Nix store.
      '';
    };

    settings = lib.mkOption {
      type = toml.type;
      default = { };
      example = lib.literalExpression ''
        {
          server.public_read = true;

          crawl = {
            enabled = true;
            operator_contact = "archive@example.org";
            max_pages_per_host = 500;
          };

          storage.tiers = [
            {
              name = "hot";
              backend = "local";
              role = "hot";
              priority = 10;
              root = "/var/lib/localwayback/hot";
            }
            {
              name = "warm";
              backend = "local";
              role = "warm";
              priority = 50;
              root = "/var/lib/localwayback/warm";
            }
          ];
        }
      '';
      description = ''
        Freeform TOML configuration, merged on top of the generated defaults.
        Every key documented in `config.example.toml` works here; the attribute
        tree maps directly onto the file (`server.bind`, `storage.tiers`, ...).

        The defaults set `server.bind` from `listenAddress`/`port`,
        `database.url`, `storage.data_dir`, one local `hot` tier at
        `${cfg.dataDir}/hot` and `auth.enabled = true`. Lists are replaced, not
        merged, so overriding `storage.tiers` replaces the default hot tier.

        Ignored when `configFile` is set.
      '';
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/etc/localwayback/config.toml";
      description = ''
        Use an existing TOML file instead of generating one from `settings`.
        The file must be readable by the service user. `settings` must stay
        empty when this is set.
      '';
    };

    extraPackages = lib.mkOption {
      type = lib.types.listOf lib.types.package;
      default = [ ];
      example = lib.literalExpression "with pkgs; [ tesseract ]";
      description = ''
        Extra packages appended to the service `PATH`, for example `tesseract`
        for OCR previews or a custom `git` build.
      '';
    };

    addToSystemPackages = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Add the package to `environment.systemPackages` so the CLI is on the
        system `PATH` for `localwayback` commands.
      '';
    };

    extraServiceConfig = lib.mkOption {
      type = lib.types.attrsOf lib.types.anything;
      default = { };
      example = lib.literalExpression ''
        {
          MemoryMax = "4G";
          RestartSec = 10;
        }
      '';
      description = ''
        Attributes merged into the systemd `serviceConfig` last, so they win over
        the hardened defaults.
      '';
    };
  };

  config = lib.mkIf cfg.enable (lib.mkMerge [
    {
      services.postgresql = lib.mkIf cfg.createDatabase {
        enable = true;
        ensureDatabases = [ cfg.databaseName ];
        ensureUsers = [
          {
            name = cfg.databaseUser;
            ensureDBOwnership = true;
          }
        ];
      };

      assertions = [
        {
          assertion = cfg.configFile == null || cfg.settings == { };
          message = ''
            services.localwayback: `settings` and `configFile` are mutually
            exclusive. Use `settings` to generate a config, or `configFile` to
            point at an existing TOML file — not both.
          '';
        }
        {
          assertion = cfg.configFile != null || cfg.baseUrl != null || cfg.listenAddress == "127.0.0.1";
          message = ''
            services.localwayback: `baseUrl` is required when listening on
            anything other than 127.0.0.1. Set
            `services.localwayback.baseUrl = "https://archive.example.com"` so
            cookies, absolute links and OAI/Memento URLs point at the public
            origin.
          '';
        }
      ];

      users.users.${cfg.user} = {
        isSystemUser = true;
        group = cfg.group;
        home = cfg.dataDir;
        createHome = false;
        description = "LocalWayback service user";
      };

      users.groups.${cfg.group} = { };

      systemd.tmpfiles.rules = [
        "d '${cfg.dataDir}' 0750 ${cfg.user} ${cfg.group} -"
      ];

      systemd.services.localwayback = {
        description = "LocalWayback archive and Wayback Machine";
        wantedBy = [ "multi-user.target" ];
        after = [ "network-online.target" ]
          ++ lib.optional cfg.createDatabase "postgresql.service";
        wants = [ "network-online.target" ];

        path = runtimePackages;
        environment = cfg.environment;

        unitConfig.RequiresMountsFor = [ cfg.dataDir ];

        serviceConfig = {
          Type = "simple";
          EnvironmentFile = lib.optional (cfg.environmentFile != null) cfg.environmentFile;
          ExecStart = utils.escapeSystemdExecArgs [
            "${cfg.package}/bin/localwayback"
            "serve"
            "--role"
            cfg.role
            "--config"
            configPath
          ];
          User = cfg.user;
          Group = cfg.group;
          WorkingDirectory = cfg.dataDir;
          Restart = "on-failure";
          RestartSec = 5;
          TimeoutStopSec = 45;
          UMask = "0027";
          LimitNOFILE = 65536;

          NoNewPrivileges = true;
          PrivateTmp = true;
          ProtectSystem = "strict";
          ProtectHome = true;
          ProtectKernelTunables = true;
          ProtectKernelModules = true;
          ProtectControlGroups = true;
          LockPersonality = true;
          RestrictSUIDSGID = true;
          ReadWritePaths = [ cfg.dataDir ] ++ lib.optional cfg.createDatabase "/run/postgresql";
        }
        // cfg.extraServiceConfig;
      };

      environment.systemPackages = lib.mkIf cfg.addToSystemPackages [ cfg.package ];

      networking.firewall.allowedTCPPorts = lib.mkIf cfg.openFirewall [ cfg.port ];
    }

    (lib.mkIf (cfg.configFile == null) {
      environment.etc."localwayback/config.toml".source = generatedConfig;
    })
  ]);
}

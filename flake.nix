{
  description = "etd: reach tmux on any machine from E.T. over iroh";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The manymux node that etd installs next to itself: v0.2.2, by its commit,
    # because a tag can move (crates/etd and crates/et-link pin the same commit
    # in Cargo.toml; scripts/check-pins.sh).
    manymux = {
      url = "github:rayfish/manymux/ee00f0786ea67ad65e780a9b47e554461f009c50";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      manymux,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      # Not `manymux` inside `packages`: the package of that name would shadow it.
      manymuxSrc = manymux;
    in
    {
      packages = forAll (pkgs: rec {
        etd = pkgs.rustPlatform.buildRustPackage {
          pname = "etd";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
          # The commit, for `etd version --json` and `etd status --json`
          # (crates/etd/src/revision.rs): `src` has no .git. With changes not
          # committed, `dirtyRev` ("<commit>-dirty"). So each commit builds a
          # new etd, also one that changes only the docs.
          env.ETD_REVISION = self.rev or self.dirtyRev or "";
          # Only what cargo and cargo-nextest read.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./.config/nextest.toml
              ./crates
              # Built into `etd update`.
              ./install.sh
            ];
          };
          cargoLock = {
            lockFile = ./Cargo.lock;
            # manymux, a git dependency: etd (events) and et-link use its client core.
            outputHashes."manymux-0.2.2" = "sha256-gCK68CXHvz5MhRBomft6doBvRIwhAv4blezmknXZWZw=";
          };
          cargoBuildFlags = [
            "-p"
            "etd"
          ];
          # The end-to-end test needs tmux and loopback networking; unit tests only.
          # Not et-link: the daemon does not use it, and its uniffi build doubles the
          # build time (`cargo test --workspace` tests it).
          cargoTestFlags = [
            "-p"
            "etd"
            "-p"
            "et-proto"
            "-p"
            "et-transcript"
            "--lib"
          ];
          # cargo-nextest, as scripts/test.sh: each test in a process of its own.
          # Its profile `nix` (.config/nextest.toml) ends a test after 10 minutes,
          # so a hung test fails the build instead of holding a nix-daemon build
          # for days (Board #469).
          useNextest = true;
          env.NEXTEST_PROFILE = "nix";
          # The tests run git on local repositories, and ps (answer, slots).
          nativeCheckInputs = [
            pkgs.git
            pkgs.unixtools.ps
          ];
          meta = {
            description = "Reach tmux on this machine from E.T. over iroh";
            license = with pkgs.lib.licenses; [
              mit
              asl20
            ];
            mainProgram = "etd";
          };
        };

        # `mm`: persistent terminal sessions (https://github.com/rayfish/manymux).
        manymux = pkgs.rustPlatform.buildRustPackage {
          pname = "manymux";
          version = (pkgs.lib.importTOML "${manymuxSrc}/Cargo.toml").package.version;
          src = manymuxSrc;
          cargoLock.lockFile = "${manymuxSrc}/Cargo.lock";
          # build.rs reads the commit from git, which the Nix sandbox does not have.
          env.MM_COMMIT = builtins.substring 0 8 manymuxSrc.rev;
          cargoBuildFlags = [
            "--bin"
            "mm"
          ];
          # Its end-to-end tests drive a stub ssh and real PTYs; upstream CI runs them.
          doCheck = false;
          meta = {
            description = "Persistent terminal sessions across machines";
            homepage = "https://github.com/rayfish/manymux";
            license = pkgs.lib.licenses.mpl20;
            mainProgram = "mm";
          };
        };

        default = etd;
      });

      # Home Manager: `services.etd.enable = true;` runs etd as a user service
      # (systemd on Linux, launchd on macOS), and next to it the manymux node
      # with MM_SSH=etd-ssh, so `mm` reaches every machine of the network.
      # Add a device with `etd invite`, a machine with `etd invite --machine`.
      homeManagerModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        let
          cfg = config.services.etd;
          system = pkgs.stdenv.hostPlatform.system;
          exe = lib.getExe cfg.package;
          mm = lib.getExe cfg.manymux.package;
          etdSsh = "${cfg.package}/bin/etd-ssh";
          logs = "${config.home.homeDirectory}/Library/Logs";
          # The same path after each upgrade, unlike one in the Nix store.
          profileBin = "${config.home.profileDirectory}/bin";
          etdEnv =
            lib.optionalAttrs (cfg.manymux.enable && cfg.manymux.manageHosts) { ETD_MANYMUX_HOSTS = "1"; }
            // lib.optionalAttrs (cfg.notifyCommand != null) { ETD_NOTIFY_COMMAND = cfg.notifyCommand; }
            // lib.optionalAttrs (cfg.activityCommand != null) { ETD_ACTIVITY_COMMAND = cfg.activityCommand; }
            // lib.optionalAttrs (cfg.relays != [ ]) { ETD_RELAYS = lib.concatStringsSep "," cfg.relays; }
            // lib.optionalAttrs (cfg.forward != [ ]) { ETD_FORWARD = lib.concatStringsSep "," cfg.forward; }
            // lib.optionalAttrs (cfg.port != null) { ETD_PORT = toString cfg.port; }
            // lib.optionalAttrs (cfg.board != null) { ETD_BOARD = cfg.board; }
            // lib.optionalAttrs (cfg.downloads != null) { ETD_DOWNLOADS = cfg.downloads; }
            // lib.optionalAttrs (cfg.logFile != null) { ETD_LOG_FILE = cfg.logFile; }
            // lib.optionalAttrs (cfg.proxy.listen != null) {
              ETD_PROXY = cfg.proxy.listen;
              ETD_PROXY_VIA = cfg.proxy.via;
            }
            // lib.optionalAttrs (cfg.proxy.listen != null && cfg.proxy.routes != [ ]) {
              ETD_PROXY_ROUTE = lib.concatStringsSep "," cfg.proxy.routes;
            }
            // lib.optionalAttrs (cfg.lanBookmarks != { }) {
              ETD_LAN_BOOKMARKS = lib.concatStringsSep "," (lib.mapAttrsToList (name: url: "${name}=${url}") cfg.lanBookmarks);
            };
          # systemd splits Environment= on spaces unless each assignment is quoted,
          # reads `\` escapes in the quotes, and replaces `%` specifiers
          # (service.rs, unit_word).
          systemdEnv = lib.mapAttrsToList (
            k: v:
            "\"${k}=${
              lib.replaceStrings [ "\\" "\"" "%" "\n" "\r" ] [ "\\\\" "\\\"" "%%" "\\n" "\\r" ] v
            }\""
          ) etdEnv;
        in
        {
          options.services.etd = {
            enable = lib.mkEnableOption "etd, which lets E.T. reach this machine over iroh";
            package = lib.mkOption {
              type = lib.types.package;
              default = self.packages.${system}.etd;
              description = "The etd package.";
            };
            notifyCommand = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              description = "Run for a bell in a manymux session nobody saw (ETD_NOTIFY_COMMAND; see docs/PROTOCOL.md).";
            };
            activityCommand = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              description = "On the Board's machine: run for each Live Activity push of a working agent (ETD_ACTIVITY_COMMAND; see docs/PROTOCOL.md).";
            };
            relays = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              example = [ "https://relay.example.org" ];
              description = ''
                Your own iroh relays (ETD_RELAYS). Empty: n0's public relays and n0's
                address lookup. Set: these relays, n0's address lookup, and n0's relays
                only while none of these answers. See README.md.
              '';
            };
            port = lib.mkOption {
              # Not types.port: it takes 0, with which etd does not start.
              type = lib.types.nullOr (lib.types.ints.between 1 65535);
              default = null;
              example = 44256;
              description = ''
                A fixed UDP port (ETD_PORT); etd also asks the router to forward it
                (UPnP, NAT-PMP, PCP), so members outside the LAN connect directly.
                Open it in the firewall. Null: a random port, no port mapping.
              '';
            };
            board = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              example = "trigkey";
              description = "The machine that keeps the Board (ETD_BOARD). Null: the network's first Logbook archive by name.";
            };
            downloads = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              example = "~/Downloads/etd";
              description = "Where files sent to this machine go (ETD_DOWNLOADS); a leading `~/` is the home directory. Null: ~/etd-downloads.";
            };
            logFile = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              example = "~/.local/state/etd/etd.log";
              description = ''
                Append etd's log to this file (ETD_LOG_FILE); a leading `~/` is the
                home directory. Null: the journal, on macOS ~/Library/Logs/etd.log.
              '';
            };
            forward = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
              example = [
                "*.local:*"
                "192.168.0.0/24:*"
              ];
              description = ''
                What a member of the network may reach through this machine, for LAN
                web pages in the app (ETD_FORWARD): `host:port` rules, `*` allowed,
                networks as CIDRs. Empty: off. Loopback and link-local only by an
                exact rule. See README.md.
              '';
            };
            proxy = {
              listen = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                example = "127.0.0.1:8080";
                description = "Run `etd proxy` here (ETD_PROXY): this machine's browser reaches the LAN of `via` through it. A loopback address. Null: off.";
              };
              via = lib.mkOption {
                type = lib.types.str;
                default = "";
                example = "trigkey";
                description = "The machine whose etd opens the LAN connections (ETD_PROXY_VIA); it needs `forward` rules.";
              };
              routes = lib.mkOption {
                type = lib.types.listOf lib.types.str;
                default = [ ];
                example = [ "192.168.0.0/24" ];
                description = "Extra IPv4 networks the auto-config file sends through the proxy, besides *.local (ETD_PROXY_ROUTE).";
              };
            };
            lanBookmarks = lib.mkOption {
              type = lib.types.attrsOf lib.types.str;
              default = { };
              example = {
                Seerr = "http://seerr.local";
              };
              description = "LAN web pages this machine offers to the app's Browser (ETD_LAN_BOOKMARKS): name → http(s) URL. No comma or new line in either, and no `=` in a name.";
            };
            claudeHooks = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = "Keep etd's Board hooks in Claude Code's ~/.claude/settings.json (`etd hook install` at each switch; other hooks there stay). Each agent then sees the Board and its messages.";
            };
            manymux = {
              enable = lib.mkOption {
                type = lib.types.bool;
                default = true;
                description = "Also run the manymux node (`mm daemon`), with MM_SSH=etd-ssh for it and for your shells.";
              };
              package = lib.mkOption {
                type = lib.types.package;
                default = self.packages.${system}.manymux;
                description = "The manymux package.";
              };
              manageHosts = lib.mkOption {
                type = lib.types.bool;
                default = true;
                description = "Keep manymux's machine list (hosts.toml) equal to the network's machines.";
              };
            };
          };

          config = lib.mkIf cfg.enable (
            lib.mkMerge [
              {
                home.packages = [ cfg.package ];
                assertions = [
                  {
                    assertion = cfg.proxy.listen == null || lib.trim cfg.proxy.via != "";
                    message = "services.etd.proxy.listen needs services.etd.proxy.via: the machine that opens the LAN connections.";
                  }
                ]
                ++ lib.mapAttrsToList (name: url: {
                  # ETD_LAN_BOOKMARKS is `name=url,name=url`.
                  assertion = builtins.match "[^,=\n]*[^,=[:space:]][^,=\n]*" name != null && builtins.match "https?://[^,\n]+" url != null;
                  message = "services.etd.lanBookmarks: ${builtins.toJSON name} = ${builtins.toJSON url}: a name without `,`, `=` and new lines, and an http(s) URL without `,` and new lines.";
                }) cfg.lanBookmarks;
              }
              # settings.json is Claude Code's own file (it writes there too): edit it, do not own it.
              (lib.mkIf cfg.claudeHooks {
                home.activation.etdClaudeHooks = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
                  run ${exe} hook install
                '';
              })
              # Your shell's etd commands (`etd join`, etd-probe) use the same relays.
              (lib.mkIf (cfg.relays != [ ]) { home.sessionVariables.ETD_RELAYS = lib.concatStringsSep "," cfg.relays; })
              (lib.mkIf pkgs.stdenv.hostPlatform.isLinux {
                systemd.user.services.etd = {
                  Unit.Description = "etd: reach this machine from E.T. over iroh";
                  Service = {
                    ExecStart = exe;
                    Restart = "always";
                    RestartSec = 2;
                    Environment = systemdEnv;
                  };
                  Install.WantedBy = [ "default.target" ];
                };
              })
              (lib.mkIf pkgs.stdenv.hostPlatform.isDarwin {
                launchd.agents.etd = {
                  enable = true;
                  config = {
                    ProgramArguments = [ exe ];
                    RunAtLoad = true;
                    KeepAlive = true;
                    EnvironmentVariables = etdEnv;
                    StandardOutPath = "${logs}/etd.log";
                    StandardErrorPath = "${logs}/etd.log";
                  };
                };
              })

              (lib.mkIf cfg.manymux.enable (
                lib.mkMerge [
                  {
                    home.packages = [ cfg.manymux.package ];
                    # Your own `mm ls` / `mm attach` reach other machines through etd (D5).
                    home.sessionVariables.MM_SSH = etdSsh;
                  }
                  (lib.mkIf pkgs.stdenv.hostPlatform.isLinux {
                    systemd.user.services.manymux = {
                      Unit = {
                        Description = "manymux node: persistent terminal sessions";
                        # A restart ends every session on this machine. Never on a
                        # deploy; pick up a new mm with `systemctl --user restart manymux`.
                        X-RestartIfChanged = false;
                        # Never give up on the socket (see ExecStartPre).
                        StartLimitIntervalSec = 0;
                      };
                      Service = {
                        # Any `mm` command starts a node when none listens. One
                        # that did so while this unit was down holds the socket:
                        # end it if it has no sessions, else fail and try again.
                        ExecStartPre = "-${mm} stop";
                        # --no-notify: etd sends bells on (ETD_NOTIFY_COMMAND).
                        ExecStart = "${mm} daemon --no-notify";
                        # Started = this node listens, so that `systemctl --user
                        # restart manymux && mm checkpoint restore` is safe. 75:
                        # another process has the socket (service.rs, the same).
                        ExecStartPost = "${pkgs.runtimeShell} -c '\"$$0\" node-ready \"$$1\"; [ $$? != 75 ]' ${lib.getExe cfg.package} $MAINPID";
                        Environment = [ "MM_SSH=${etdSsh}" ];
                        Restart = "on-failure";
                        RestartSec = 2;
                      };
                      Install.WantedBy = [ "default.target" ];
                    };
                  })
                  (lib.mkIf pkgs.stdenv.hostPlatform.isDarwin {
                    launchd.agents.manymux = {
                      enable = true;
                      # Home Manager loads an agent again when its plist changes,
                      # and that ends every session. So no store paths here: the
                      # plist stays the same over an upgrade of mm or etd. Pick
                      # up a new mm with `launchctl kickstart -k
                      # gui/$UID/org.nix-community.home.manymux`.
                      config = {
                        # launchd has no ExecStartPre: see the systemd unit.
                        ProgramArguments = [
                          "/bin/sh"
                          "-c"
                          "\"$0\" stop; exec \"$0\" \"$@\""
                          "${profileBin}/mm"
                          "daemon"
                          "--no-notify"
                        ];
                        EnvironmentVariables.MM_SSH = "${profileBin}/etd-ssh";
                        RunAtLoad = true;
                        KeepAlive = true;
                        StandardErrorPath = "${logs}/manymux-daemon.log";
                      };
                    };
                  })
                ]
              ))
            ]
          );
        };

      # `nix flake check`, or only the module, without a build of etd:
      # `nix build .#checks.x86_64-linux.module`.
      checks = forAll (pkgs: {
        module = import ./nix/module-test.nix {
          inherit pkgs;
          module = self.homeManagerModules.default;
        };
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          # No pkgs.gcc: mkShell brings the C compiler of each system. On macOS
          # that is clang, and a program that gcc links there aborts at its first
          # panic, also a caught one ("failed to initiate panic, error 5").
          packages = [
            pkgs.rustc
            pkgs.cargo
            # scripts/test.sh runs the tests with it (.config/nextest.toml).
            pkgs.cargo-nextest
            pkgs.clippy
            pkgs.rustfmt
            pkgs.tmux
            # scripts/affected.sh and check-pins.sh read JSON.
            pkgs.jq
            # The fake Pi of et-link's tests/live.rs; without node they skip.
            pkgs.nodejs-slim
            # The manymux tests need `mm` (they run their own node).
            self.packages.${pkgs.stdenv.hostPlatform.system}.manymux
          ];
          RUST_BACKTRACE = "1";
        };
      });
    };
}

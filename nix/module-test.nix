# The Home Manager module, evaluated without Home Manager: what it refuses, and
# what it writes. The build of this derivation is empty; a test that fails
# stops the evaluation and names itself.
{ pkgs, module }:
let
  inherit (pkgs) lib;

  # The options of Home Manager that the module sets or reads.
  homeManager =
    let
      any = lib.mkOption {
        type = lib.types.anything;
        default = { };
      };
    in
    {
      options = {
        assertions = lib.mkOption { type = lib.types.listOf lib.types.anything; };
        home.packages = lib.mkOption { type = lib.types.listOf lib.types.package; };
        home.homeDirectory = lib.mkOption { default = "/home/u"; };
        home.profileDirectory = lib.mkOption { default = "/home/u/.nix-profile"; };
        home.sessionVariables = any;
        home.activation = any;
        systemd.user.services = any;
        launchd.agents = any;
      };
    };

  fake = name: version: pkgs.writeShellScriptBin name "echo ${version}";

  # The module's config on `system`, with the packages of `version`.
  on =
    system: version: settings:
    (lib.evalModules {
      modules = [
        homeManager
        module
        {
          _module.args.pkgs = pkgs // {
            stdenv = pkgs.stdenv // {
              hostPlatform = lib.systems.elaborate system;
            };
          };
          services.etd = lib.mkMerge [
            {
              enable = true;
              package = fake "etd" version;
              manymux.package = fake "mm" version;
            }
            settings
          ];
        }
      ];
    }).config;
  linux = on "x86_64-linux" "1";
  darwin = on "aarch64-darwin";

  env = settings: (linux settings).systemd.user.services.etd.Service.Environment;
  evaluates = value: (builtins.tryEval (builtins.deepSeq value true)).success;
  refused = settings: lib.any (a: !a.assertion) (linux settings).assertions;
  bookmark = name: url: { lanBookmarks.${name} = url; };

  tests = {
    "a port" = lib.elem ''"ETD_PORT=44256"'' (env { port = 44256; });
    "no port 0" = !evaluates (env { port = 0; });
    "no port above 65535" = !evaluates (env { port = 65536; });

    "a proxy" = !refused {
      proxy.listen = "127.0.0.1:8080";
      proxy.via = "trigkey";
    };
    "no proxy without via" = refused { proxy.listen = "127.0.0.1:8080"; };
    "no proxy with a blank via" = refused {
      proxy.listen = "127.0.0.1:8080";
      proxy.via = " ";
    };

    "a bookmark" = !refused (bookmark "My Seerr" "http://seerr.local/?a=b");
    "no comma in a bookmark's name" = refused (bookmark "a,b" "http://a.local");
    "no = in a bookmark's name" = refused (bookmark "a=b" "http://a.local");
    "no new line in a bookmark's name" = refused (bookmark "a\nb" "http://a.local");
    "no bookmark without a name" = refused (bookmark " " "http://a.local");
    "no comma in a bookmark's URL" = refused (bookmark "a" "http://a.local/?x=1,2");
    "no bookmark that is not http(s)" = refused (bookmark "a" "ftp://a.local");

    "systemd reads the value back" =
      env { notifyCommand = "a \"b\" \\c 50% $x\nd"; } == [
        ''"ETD_MANYMUX_HOSTS=1"''
        ''"ETD_NOTIFY_COMMAND=a \"b\" \\c 50%% $x\nd"''
      ];

    "board, downloads and logFile" = lib.all (e: lib.elem e (env {
      board = "trigkey";
      downloads = "~/in";
      logFile = "~/etd.log";
    })) [
      ''"ETD_BOARD=trigkey"''
      ''"ETD_DOWNLOADS=~/in"''
      ''"ETD_LOG_FILE=~/etd.log"''
    ];

    # Else Home Manager loads the node again, which ends every session.
    "an upgrade leaves the node's plist as it is" =
      (darwin "1" { }).launchd.agents.manymux == (darwin "2" { }).launchd.agents.manymux;
    "an upgrade does change etd's plist" =
      (darwin "1" { }).launchd.agents.etd != (darwin "2" { }).launchd.agents.etd;
  };

  failed = lib.attrNames (lib.filterAttrs (_: passed: !passed) tests);
in
if failed == [ ] then
  pkgs.runCommand "etd-module-test" { } "touch $out"
else
  throw "nix/module-test.nix, failed: ${lib.concatStringsSep "; " failed}"

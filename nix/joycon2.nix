{pkgs}: let
  python = pkgs.python3.withPackages (ps: [ps.bleak]);
in
  pkgs.writeShellScriptBin "stargaze-joycon2" ''
    exec ${python}/bin/python3 ${../scripts/joycon2.py} "$@"
  ''

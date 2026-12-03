# Local install settings: /etc/theos-local/default.nix, a NixOS module kept
# outside this (public) repo for values that belong to one machine and its
# home: LAN addresses, the owner's devices, the physical monitor layout.
#
# Flakes evaluate purely and can't read paths outside the repo, so
# `theos gen switch` passes --impure. In a pure evaluation (a plain
# `nixos-rebuild --flake`, CI) `builtins.currentSystem` is missing, the file
# is skipped, and the build warns instead of failing.
{ lib, ... }:

let
  path = /etc/theos-local/default.nix;
  impure = builtins ? currentSystem;
  present = impure && builtins.pathExists path;
in
{
  imports = lib.optional present path;
  warnings = lib.optional (!impure)
    "TheOS: pure evaluation, so /etc/theos-local/default.nix was not loaded. Use `theos gen switch` (or pass --impure).";
}

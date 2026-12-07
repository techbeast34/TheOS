{
  description = "TheOS: an operating system whose primary user is Claude";

  # Stable NixOS. The channel tarball works without GitHub API access;
  # flake.lock pins the exact revision.
  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-26.05/nixexprs.tar.xz";
  # unstable, for exactly one package: claude-code. Stable 26.05 lags behind
  # upstream releases (we needed 2.1.228+ for Remote Control; stable only
  # has 2.1.223), and nothing else on this system needs to move off stable
  # just to get a newer client.
  inputs.nixpkgs-unstable.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";
  # Secure Boot (signed boot chain). Off unless theos.secureBoot.enable.
  inputs.lanzaboote.url = "github:nix-community/lanzaboote/v1.2.0";
  inputs.lanzaboote.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { self, nixpkgs, nixpkgs-unstable, lanzaboote }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs {
        inherit system;
        config.allowUnfree = true;
      }));
    in
    {
      packages = forAll (pkgs: rec {
        theos = pkgs.callPackage ./nix/pkgs/theos.nix { };
        theos-ghost = pkgs.callPackage ./nix/pkgs/theos-ghost.nix { };
        default = theos;
      } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
        installer-iso = self.nixosConfigurations.installer.config.system.build.isoImage;
        vm = self.nixosConfigurations.vm.config.system.build.vm;
        # The Windows VM's Bridge app ("Desk Companion"), as a generic installer.
        bridge-win = pkgs.callPackage ./nix/pkgs/bridge-win.nix { };
      } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-linux") {
        installer-iso = self.nixosConfigurations.installer-aarch64.config.system.build.isoImage;
        vm = self.nixosConfigurations.vm-aarch64.config.system.build.vm;
      });

      overlays.default = final: prev: {
        theos = final.callPackage ./nix/pkgs/theos.nix { };
        theos-ghost = final.callPackage ./nix/pkgs/theos-ghost.nix { };
        claude-code = (import nixpkgs-unstable {
          inherit (final) system;
          config.allowUnfree = true;
        }).claude-code;
      };

      nixosModules.theos = {
        imports = [ ./nix/modules/theos lanzaboote.nixosModules.lanzaboote ];
        nixpkgs.overlays = [ self.overlays.default ];
      };

      # The owner's rig: Ryzen 7 9800X3D + RTX 5070.
      nixosConfigurations.rig = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.theos
          ./nix/modules/hardware
          ./nix/modules/hardware/rig.nix
          ./nix/hosts/rig
        ];
      };

      # Any PC: what theos-install sets up by default. The machine's hardware
      # configuration and GPU come from /etc/theos-local.
      # No fixed `system`: the generated hardware configuration sets
      # nixpkgs.hostPlatform (x86_64-linux or aarch64-linux).
      nixosConfigurations.generic = nixpkgs.lib.nixosSystem {
        modules = [
          self.nixosModules.theos
          ./nix/modules/hardware
          ./nix/hosts/generic
        ];
      };

      # Try TheOS without installing: `nix run github:techbeast34/TheOS#vm`.
      nixosConfigurations.vm = nixpkgs.lib.nixosSystem {
        modules = [
          self.nixosModules.theos
          ./nix/modules/hardware
          ./nix/hosts/generic
          ./nix/hosts/vm.nix
        ];
      };

      # The same VM for ARM: Apple Silicon Macs (UTM), ARM servers.
      nixosConfigurations.vm-aarch64 = nixpkgs.lib.nixosSystem {
        modules = [
          self.nixosModules.theos
          ./nix/modules/hardware
          ./nix/hosts/generic
          ./nix/hosts/vm.nix
          { nixpkgs.hostPlatform = "aarch64-linux"; }
        ];
      };

      # Installer for ARM machines (e.g. a UTM VM on an Apple Silicon Mac).
      nixosConfigurations.installer-aarch64 = nixpkgs.lib.nixosSystem {
        system = "aarch64-linux";
        specialArgs = { theosSrc = self; };
        modules = [ ./nix/installer ];
      };

      # Bootable USB installer: `nix build .#installer-iso`.
      nixosConfigurations.installer = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        specialArgs = { theosSrc = self; };
        modules = [ ./nix/installer ];
      };

      checks = forAll (pkgs: { theos = self.packages.${pkgs.stdenv.hostPlatform.system}.theos; });
    };
}

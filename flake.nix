{
  description = "TheOS: an operating system whose primary user is Claude";

  # Stable NixOS. The channel tarball works without GitHub API access;
  # flake.lock pins the exact revision.
  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-26.05/nixexprs.tar.xz";

  outputs = { self, nixpkgs }:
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
      });

      overlays.default = final: prev: {
        theos = final.callPackage ./nix/pkgs/theos.nix { };
        theos-ghost = final.callPackage ./nix/pkgs/theos-ghost.nix { };
      };

      nixosModules.theos = {
        imports = [ ./nix/modules/theos ];
        nixpkgs.overlays = [ self.overlays.default ];
      };

      # The owner's rig: Ryzen 7 9800X3D + RTX 5070.
      nixosConfigurations.rig = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.theos
          ./nix/modules/hardware/rig.nix
          ./nix/hosts/rig
        ];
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

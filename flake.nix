{
  description = "cron-backup: scheduled backup, restore drill and recovery";

  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      # nix develop            — a shell with everything the tool and tests need
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ postgresql_16 age rclone curl gnutar ];
        };
      });
    };
}

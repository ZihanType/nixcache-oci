{ pkgs ? import ../nixpkgs.nix }:
{
  static = import ./static.nix { inherit pkgs; };
  vmtest = import ./vmtest.nix { inherit pkgs; };
}

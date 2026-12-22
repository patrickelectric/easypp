{
  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs =
    { self, nixpkgs, ... }:
    let
      inherit (nixpkgs) lib;

      forAllSystems = lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          cargofile = lib.fromTOML (builtins.readFile ./Cargo.toml);
        in
        {
          default = self.packages.${system}.easypp;
          easypp = pkgs.rustPlatform.buildRustPackage {
            pname = "easypp";
            inherit (cargofile.workspace.package) version;

            strictDeps = true;
            __structuredAttrs = true;

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.aws-lc pkgs.zstd ];

            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.gitTracked ./.;
            };

            cargoLock.lockFile = ./Cargo.lock;

            doCheck = false;

            meta = {
              mainProgram = "easypp";
              description = cargofile.package.description;
              homepage = "https://github.com/tcanabrava/easypp";
              license = lib.licenses.mit;
            };
          };
        }
      );
    };
}

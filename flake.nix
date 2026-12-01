{
  description = "peek terminal file viewer";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "peek";
            version = "1.0.4";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [ pkgs.pkg-config ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isx86_64 [ pkgs.nasm ];
            buildInputs = [ pkgs.pdfium pkgs.zstd pkgs.oniguruma pkgs.sqlite ];
            doCheck = false;

            cargoBuildFlags = [ "--bin" "peek" ];

            postInstall = ''
              ln -s ${pkgs.pdfium}/lib/libpdfium.so $out/bin/libpdfium.so
            '';

            meta = {
              description = "Modern terminal file viewer";
              mainProgram = "peek";
              platforms = systems;
            };
          };
        });
    };
}

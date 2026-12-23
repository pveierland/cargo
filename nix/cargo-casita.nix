{
  cargo,
  casita-cargo-storage,
  coreutils,
  lib,
  rustc,
  stdenv,
}:
stdenv.mkDerivation {
  __structuredAttrs = true;

  pname = "cargo-casita";
  inherit (cargo) version;

  src = ./cargo-casita.rs;
  dontUnpack = true;
  nativeBuildInputs = [ rustc ];
  buildPhase = ''
    runHook preBuild
    export LAUNCHER_CARGO=${lib.getExe cargo}
    export LAUNCHER_INSTALL=${lib.getExe' coreutils "install"}
    export LAUNCHER_PROVIDER=${lib.getExe casita-cargo-storage}
    rustc --edition=2024 --crate-name cargo_casita -O "$src" -o cargo
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -D cargo "$out/bin/cargo"
    runHook postInstall
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    bash ${./test-cargo-casita.sh} "$src"
    HOME=$(mktemp -d) "$out/bin/cargo" -V
    runHook postInstallCheck
  '';

  meta = cargo.meta // {
    description = "Cargo that shares build artifacts through a local Casita repository";
  };
}

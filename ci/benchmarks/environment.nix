{
  lib,
  writeShellScriptBin,
  rust-bin,
  stdenv,
  bash,
  bubblewrap,
  cacert,
  cmake,
  coreutils,
  curl,
  findutils,
  gitMinimal,
  gnumake,
  gnugrep,
  gnused,
  gnutar,
  gzip,
  openssl,
  patchelf,
  perl,
  pkg-config,
  python3,
  sqlite,
  zlib,
  zstd,
}:
let
  # Both codegen plugins require this exact compiler.
  rust = rust-bin.nightly."2026-11-13".minimal;
  tools = [
    rust
    stdenv.cc
    stdenv.cc.bintools
    bash
    bubblewrap
    cmake
    coreutils
    curl
    findutils
    gitMinimal
    gnumake
    gnugrep
    gnused
    gnutar
    gzip
    patchelf
    perl
    pkg-config
    python3
  ];
  libraries = [
    curl
    openssl
    sqlite
    zlib
    zstd
  ];
in
writeShellScriptBin "bench" ''
  export PATH=${lib.makeBinPath tools}''${PATH:+:$PATH}
  export PKG_CONFIG_PATH=${lib.makeSearchPathOutput "dev" "lib/pkgconfig" libraries}
  export SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt
  export BENCH_ENV=$(readlink -f "$0")
  export BENCH_LOADER=${stdenv.cc.bintools.dynamicLinker}
  export BENCH_LIBS=${
    lib.makeLibraryPath [
      stdenv.cc.cc
      openssl
      zlib
    ]
  }
  exec "$@"
''

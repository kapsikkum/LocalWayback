{ lib
, rustPlatform
, makeWrapper
, pkg-config
, aws-lc
, sqlite
, git
, ffmpeg-headless
, poppler-utils
, src
,
}:

rustPlatform.buildRustPackage {
  pname = "localwayback";
  version = "0.4.0";

  inherit src;

  cargoLock.lockFile = src + "/Cargo.lock";

  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];

  # nixpkgs' cargo setup hook points aws-lc-sys and libsqlite3-sys at the
  # system libraries instead of their vendored copies.
  buildInputs = [
    aws-lc
    sqlite
  ];

  doCheck = false;

  buildPhase = ''
    runHook preBuild
    cargo build --release --locked --offline -p localwayback-cli
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 target/release/localwayback $out/bin/localwayback
    wrapProgram $out/bin/localwayback \
      --prefix PATH : ${lib.makeBinPath [ git ffmpeg-headless poppler-utils ]}
    runHook postInstall
  '';

  meta = {
    description = "Self-hosted archive and Wayback Machine";
    homepage = "https://github.com/kapsikkum/LocalWayback";
    license = lib.licenses.agpl3Only;
    mainProgram = "localwayback";
    platforms = lib.platforms.unix;
  };
}

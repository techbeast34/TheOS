{ lib, rustPlatform, python3, makeWrapper }:

rustPlatform.buildRustPackage {
  pname = "theos";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
      ../../cockpit
      ../../scripts
    ];
  };

  cargoLock.lockFile = ../../Cargo.lock;
  nativeBuildInputs = [ makeWrapper ];
  buildInputs = [ python3 ];

  postInstall = ''
    install -Dm755 scripts/theos-demo $out/bin/theos-demo
    patchShebangs $out/bin/theos-demo
  '';

  meta = {
    description = "TheOS daemon (theosd) and CLI (theos)";
    mainProgram = "theos";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
  };
}

{ lib, rustPlatform, python3, makeWrapper, ntfs3g, tcpdump }:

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
  # `theos vm preflight` runs these as root, so their location is fixed at build
  # time (option_env! in crates/theos/src/vm/preflight.rs). The check phase gets
  # them on PATH too, so the real-tools test runs instead of skipping.
  nativeCheckInputs = [ ntfs3g ];
  THEOS_NTFSPROGS_BIN = "${ntfs3g}/bin";
  # `theos vm pcap` runs this as root (option_env! in crates/theos/src/vm/hands.rs).
  THEOS_TCPDUMP_BIN = "${tcpdump}/bin";

  postInstall = ''
    install -Dm755 scripts/theos-demo $out/bin/theos-demo
    patchShebangs $out/bin/theos-demo
  '';

  meta = {
    description = "TheOS daemon (theosd), CLI (theos) and USB relay (theos-usbrelay)";
    mainProgram = "theos";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
  };
}

# The Windows side of the Bridge ("Desk Companion"), cross-built for
# x86_64-pc-windows-gnu with nixpkgs' mingw-w64 toolchain, packed into a
# generic NSIS installer (makensis runs on Linux).
#
# Generic means no secrets: the key, host address and certificate fingerprint
# are never in the Nix store (world-readable). `theos vm bridge-installer`
# puts a config.json next to this installer; the installer copies it.
#
# Output: $out/share/desk-companion/DeskCompanionSetup.exe
{ lib, pkgsCross, nsis, runCommand }:

let
  mingw = pkgsCross.mingwW64;

  exe = mingw.rustPlatform.buildRustPackage {
    pname = "deskcompanion";
    version = "1.0.0";

    src = lib.fileset.toSource {
      root = ../..;
      fileset = lib.fileset.unions [
        ../../windows/bridge
        ../../crates/theos-bridge-proto
      ];
    };
    cargoRoot = "windows/bridge";
    buildAndTestSubdir = "windows/bridge";
    cargoLock.lockFile = ../../windows/bridge/Cargo.lock;

    # Rust's windows-gnu std links winpthreads through libgcc.
    buildInputs = [ mingw.windows.pthreads ];
    # Keep build paths (and with them the source tree's names) out of the binary.
    RUSTFLAGS = "--remap-path-prefix=/build=src --remap-path-prefix=/nix/store=store";
    doCheck = false;
    # Cargo's `strip = true` leaves the COFF symbol table on windows-gnu (crate
    # and type names); strip it here.
    postInstall = ''
      ${mingw.stdenv.cc.targetPrefix}strip --strip-all $out/bin/deskcompanion.exe
    '';

    meta.platforms = lib.platforms.windows;
  };

  # webview2-com loads WebView2Loader.dll at run time (raw-dylib import); ship
  # Microsoft's redistributable copy from the crate.
  loader = "${exe.cargoDeps}/webview2-com-sys-0.39.1/x64/WebView2Loader.dll";
in
runCommand "desk-companion-setup-1.0.0" {
  nativeBuildInputs = [ nsis ];
  passthru = { inherit exe; };
} ''
  mkdir build
  cp ${exe}/bin/deskcompanion.exe ${loader} build/
  cp ${../../windows/bridge/installer.nsi} build/installer.nsi
  cd build
  makensis -V3 installer.nsi
  install -Dm644 DeskCompanionSetup.exe $out/share/desk-companion/DeskCompanionSetup.exe
''

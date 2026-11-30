{ lib, stdenv, python3, gtk4, gtk4-layer-shell, gobject-introspection, wrapGAppsHook4 }:

let
  py = python3.withPackages (p: [ p.pygobject3 p.pycairo ]);
in
stdenv.mkDerivation {
  pname = "theos-ghost";
  version = "0.1.0";
  src = ../../overlay;

  nativeBuildInputs = [ wrapGAppsHook4 gobject-introspection ];
  buildInputs = [ py gtk4 gtk4-layer-shell ];
  dontBuild = true;

  installPhase = ''
    install -Dm755 theos-ghost $out/bin/theos-ghost
  '';

  # theos-ghost dlopens libgtk4-layer-shell before importing GTK.
  preFixup = ''
    gappsWrapperArgs+=(--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath [ gtk4-layer-shell ]})
  '';

  meta = {
    description = "Click-through overlay showing Claude's clicks and keystrokes";
    mainProgram = "theos-ghost";
    platforms = lib.platforms.linux;
  };
}

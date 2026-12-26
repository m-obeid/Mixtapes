{
  lib,
  stdenv,
  fetchurl,
  rustPlatform,
  pkg-config,
  wrapGAppsHook4,
  glib,
  gtk4,
  libadwaita,
  webkitgtk_6_0,
  sqlite,
  glib-networking,
  openssl,
  aws-lc,
  gst_all_1,
  yt-dlp,
  nodejs,
  ffmpeg,
}:

let
  version = lib.pipe ./com.pocoguy.Muse.metainfo.xml [
    builtins.readFile
    (builtins.match ".*<releases>[^<]*<release version=\"([^\"]+)\"[^>]*>.*")
    builtins.head
  ];

  gstPlugins = with gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
  ];

  # yt-dlp is the fallback stream resolver and the downloader. It wants a
  # JavaScript runtime for YouTube's player code, and ffmpeg to convert.
  runtimeTools = [ yt-dlp nodejs ffmpeg ];

  # The v8 crate under the PO-token minter downloads a prebuilt library in its
  # build script. The sandbox has no network, so it is fetched here and handed
  # over through RUSTY_V8_ARCHIVE. The version follows v8 in Cargo.lock.
  rustyV8Version = "130.0.7";
  rustyV8Archive = fetchurl {
    url = "https://github.com/denoland/rusty_v8/releases/download/v${rustyV8Version}/librusty_v8_release_${stdenv.hostPlatform.rust.rustcTarget}.a.gz";
    hash = {
      x86_64-linux = "sha256-pkdsuU6bAkcIHEZUJOt5PXdzK424CEgTLXjLtQ80t10=";
      aarch64-linux = "sha256-vu/ns1q+53FZ98tVCWZmsHYwwRBH1fOnTdBlhjcpkVo=";
    }.${stdenv.hostPlatform.system} or (throw "rusty_v8 archive hash not pinned for ${stdenv.hostPlatform.system}");
  };
in
rustPlatform.buildRustPackage {
  pname = "mixtapes";
  inherit version;

  src = ./.;

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    wrapGAppsHook4
    # build.rs runs glib-compile-resources for the stylesheet and icons.
    glib
  ];

  buildInputs = [
    gtk4
    libadwaita
    webkitgtk_6_0
    sqlite
    glib-networking
    # The ytmusicapi crate brings reqwest with native TLS, so openssl-sys builds too.
    openssl
    # rustls' aws-lc-rs backend pulls aws-lc-sys. nixpkgs' Cargo setup hook sets
    # AWS_LC_SYS_USE_SYSTEM=1, which requires a system AWS-LC instead of vendoring.
    aws-lc
  ] ++ gstPlugins;

  RUSTY_V8_ARCHIVE = rustyV8Archive;

  # The tests that matter need the network or a signed-in session.
  doCheck = false;

  postInstall = ''
    ln -s mixtapes $out/bin/muse
    install -Dm644 com.pocoguy.Muse.desktop $out/share/applications/com.pocoguy.Muse.desktop
    install -Dm644 com.pocoguy.Muse.metainfo.xml $out/share/metainfo/com.pocoguy.Muse.metainfo.xml
    install -Dm644 assets/icons/hicolor/scalable/apps/com.pocoguy.Muse.svg $out/share/icons/hicolor/scalable/apps/com.pocoguy.Muse.svg
    install -Dm644 assets/icons/hicolor/symbolic/apps/com.pocoguy.Muse-symbolic.svg $out/share/icons/hicolor/symbolic/apps/com.pocoguy.Muse-symbolic.svg
  '';

  preFixup = ''
    gappsWrapperArgs+=(--prefix PATH : ${lib.makeBinPath runtimeTools})
  '';

  meta = {
    description = "A modern, Linux-first YouTube Music player";
    homepage = "https://github.com/m-obeid/Mixtapes";
    license = lib.licenses.gpl3Plus;
    mainProgram = "mixtapes";
    platforms = lib.platforms.linux;
  };
}

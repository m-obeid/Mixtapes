{
  description = "Mixtapes, a Linux-first YouTube Music player written in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, utils }:
    utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };

        mixtapes = pkgs.callPackage ./package.nix { };

        gstPlugins = with pkgs.gst_all_1; [
          gstreamer
          gst-plugins-base
          gst-plugins-good
          gst-plugins-bad
        ];

        # yt-dlp is the fallback stream resolver and the downloader. It wants a
        # JavaScript runtime for YouTube's player code, and ffmpeg to convert.
        runtimeTools = [ pkgs.yt-dlp pkgs.nodejs pkgs.ffmpeg ];
      in {
        packages.default = mixtapes;

        devShells.default = pkgs.mkShell {
          inputsFrom = [ mixtapes ];
          packages = [ pkgs.cargo pkgs.rustc pkgs.clippy pkgs.rustfmt ] ++ runtimeTools;
          # GStreamer finds its plugins through this outside a wrapped binary.
          GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins;
        };
      }
    );
}

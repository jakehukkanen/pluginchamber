{
  description = "pluginchamber — Virtual GUI CLAP/VST3 Test Chamber";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs { inherit system; };
      in
      {
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            rustc
            cargo
            rustfmt
            clippy
            pkg-config
          ];

          buildInputs = with pkgs; lib.optionals stdenv.isLinux [
            xorg.xorgserver # provides Xvfb
            xorg.libX11
            xorg.libXcursor
            xorg.libXext
            xorg.libXi
            xorg.libXinerama
            xorg.libXrandr
            xorg.libXrender
            xorg.libXtst
            xorg.libxcb
            xorg.xcbutilwm
            libxkbcommon
            mesa
            libGL
            libglvnd
            alsa-lib
            fontconfig
            freetype
            xdotool
          ];

          shellHook = ''
            export LIBGL_ALWAYS_SOFTWARE=1
            export GALLIUM_DRIVER=llvmpipe
          '';
        };
      });
}

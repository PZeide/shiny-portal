{pkgs, ...}: {
  env.LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";

  languages.rust = {
    enable = true;
    wild.enable = true;
  };

  packages = with pkgs; [
    llvmPackages.clang

    libgbm
    libGL.dev
    wayland.dev
    pipewire.dev
  ];
}

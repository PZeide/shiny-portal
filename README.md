# Shiny Portal

Shiny Portal is the Wayland screenshot and screencast backend for [shiny-shell](https://github.com/PZeide/shiny-shell). Applications request a capture through `xdg-desktop-portal`. Shiny Portal handles the D-Bus request and captures the pixels. The running shell supplies the UI through its `share-picker` and `region-selector` IPC endpoints. Install both projects and make the `shiny-shell` command available on the portal service’s `PATH`.

| Portal     | What the application receives                                                                                                                                                                                                  |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| ScreenCast | One PipeWire video stream per session, showing a monitor or a window. The cursor can be hidden or embedded. At startup, the portal tries to restore a remembered selection and opens the shell picker when it needs a new one. |
| Screenshot | A file URI for a PNG of the area selected in the shell. The portal accounts for output scaling and rotation and writes the finished image in a private directory.                                                              |

## Session requirements

Run the shell and portal on the same Wayland session and user D-Bus. The compositor must support `ext-image-copy-capture-v1` and the corresponding `ext-image-capture-source-v1` source manager. Window sharing also uses `ext-foreign-toplevel-list-v1`. Screencasts need a running PipeWire server. Screenshots need a readable shared-memory format from the compositor.

## Set up on NixOS

Add `inputs.shiny-portal.url = "github:PZeide/shiny-portal";` to your system flake. In a NixOS module with access to `inputs` and `pkgs`, register the package and select it for the two interfaces. This example uses the Hyprland desktop configuration. Use the entry for your desktop and keep your existing preferences for other portals.

```nix
xdg.portal = {
  enable = true;

  extraPortals = [
    inputs.shiny-portal.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];

  config.hyprland = {
    "org.freedesktop.impl.portal.ScreenCast" = [ "shiny" ];
    "org.freedesktop.impl.portal.Screenshot" = [ "shiny" ];
  };
};
```

## Capture settings

The portal reads its TOML configuration when the backend starts and creates a file with these defaults on first use. With `XDG_CONFIG_HOME` set, the path is `$XDG_CONFIG_HOME/shiny/portal-config.toml`. If the variable is empty or unset, hte portal uses `~/.config/xdg-desktop-portal-shiny/config.toml`.

```toml
max_fps = 0
screencast_buffer_mode = "auto"
screenshot_png_compression = "default"
```

| Setting                      | Accepted values                         | Effect                                                                                                                                                                                                                                                                                                    |
| ---------------------------- | --------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `max_fps`                    | Nonnegative integer, default `0`        | Caps screencast capture requests per second. `0` removes the cap.                                                                                                                                                                                                                                         |
| `screencast_buffer_mode`     | `"auto"` (default), `"dmabuf"`, `"shm"` | Auto prefers DMA-BUF and permits shared-memory fallback. `"dmabuf"` requires a working GPU allocation and a compatible format and modifier. `"shm"` skips GPU probing and offers only shared-memory buffers. Both forced modes require the compositor and PipeWire consumer to support the selected path. |
| `screenshot_png_compression` | `"default"` (default), `"fast"`         | The default balances encoding time and file size. Fast prioritizes encoding speed and can produce larger PNGs. Both preserve the same pixels.                                                                                                                                                             |

# "Cast Video" in the Windows 11 context menu

Right-click a video file in File Explorer and pick **Cast Video** — Stream to
Player starts and casts that file to the configured DLNA TV.

## How it is wired

| Piece | Purpose |
| --- | --- |
| `../context_menu/` | Rust COM DLL (`StpContextMenu.dll`) implementing `IExplorerCommand`. |
| `AppxManifest.xml` | Sparse MSIX package that registers the COM server (`com:SurrogateServer`) and the `windows.fileExplorerContextMenus` extension. |
| `install-context-menu.ps1` | Builds, packs, signs and registers everything; also installs a classic verb fallback. |

The command runs the installed `Stream-to-Player.exe` with the selected file.
That executable already implements local-file casting, and when the tray
instance is running it hands the proxy session over to it and exits, so no
extra processes are left behind.

## Casting to a specific TV

**Cast Video** has a submenu listing the DLNA renderers found on the network
(including the saved one). Picking a device casts to it without changing the
configured TV: the shell runs

```text
Stream-to-Player.exe --device "<control URL>" "<video file>"
```

The shell asks for sub-commands while the menu is opening, so the list cannot
come from a live SSDP scan. Stream to Player writes the discovered renderers to
`%TEMP%\stream_to_player_devices.txt` (one `name<TAB>control URL` line per TV)
after every discovery run, and seeds it with the saved TV at startup. While the
app is running it re-sweeps the network automatically every five minutes, so
devices that appear or disappear show up in the menu without running *Find TV*.
A failed sweep never empties the list. Right after a fresh install the submenu
may therefore contain only the configured TV until the first scan completes.

Every cast starts by sending `Stop` to the target renderer, then announces the
new stream (`SetAVTransportURI` + `Play`), so the previous playback is always
torn down before the new one starts.

For a sparse package the shell resolves `com:Class/@Path` against the package's
*external location* (the folder passed to `Add-AppxPackage -ExternalLocation`),
not against the package folder in `WindowsApps`. `StpContextMenu.dll` is
therefore installed next to `Stream-to-Player.exe`. If that copy is missing the
entry silently never shows up in the menu.

## Install

```powershell
pwsh -ExecutionPolicy Bypass -File .\install-context-menu.ps1
```

What it does:

1. Adds a classic **Cast Video** verb (HKCU only, no elevation) for all
   supported video types — visible under *Show more options*.
2. Builds `StpContextMenu.dll` (`cargo build --release`) and copies it next to
   `Stream-to-Player.exe`, where the shell looks for the COM server.
3. Packs a sparse MSIX (the application binary stays outside the package) and
   signs it with a self-signed certificate stored in the user profile.
4. Registers the package with `Add-AppxPackage -ExternalLocation`, which needs
   **one UAC prompt** because the package signature must be trusted
   machine-wide (the certificate is imported into `LocalMachine\TrustedPeople`,
   falling back to `LocalMachine\Root`).

Restart File Explorer (or sign out and back in) if the entry does not appear
right away, or pass `-RestartExplorer` to the script.

## Uninstall

```powershell
pwsh -ExecutionPolicy Bypass -File .\install-context-menu.ps1 -Uninstall
```

Removes the package, the classic verbs and the signing certificate.

## Notes

* `show-context-menu.ps1` opens the modern context menu for a test file and
  prints what UI Automation sees; it is only a development aid.
* `AppxManifest.xml` must keep `Publisher="CN=Stream to Player"` in sync with
  the certificate subject (`$CertSubject` in the script).
* The COM class ID `7E3C1A5B-2D4F-4B9A-9C81-6F2E5A0D3B47` is referenced in
  three places: `AppxManifest.xml` (`com:Class`, `desktop5:Verb`), the script,
  and `../context_menu/src/lib.rs` (`CLSID_CAST_COMMAND`).
* Troubleshooting: the COM server appends to `%TEMP%\stp_context_menu.log`
  (`GetState`/`Invoke` calls). No log lines while right-clicking a video means
  Explorer never loaded the DLL — usually `StpContextMenu.dll` is missing next
  to `Stream-to-Player.exe` or the package is not registered.
* The manifest must not set `EntryPoint` while `uap10:RuntimeBehavior="win32App"`
  is present; `makeappx` refuses to pack such a manifest.
* The supported extension list exists in two places and must stay in sync:
  `../src/config.rs` (`is_video_file`) and `../context_menu/src/lib.rs`
  (`VIDEO_EXTENSIONS`). The package registers the verb for every item
  (`desktop5:ItemType Type="*"`); the COM server returns `ECS_HIDDEN` from
  `GetState` for anything that is not a video, so the entry only shows up for
  video files.
* The DLL is x64; the manifest declares `ProcessorArchitecture="x64"`.

## Sharing local folders over DLNA

Stream to Player also acts as a **DLNA MediaServer**, so a phone or TV on the
same network can browse and play files from folders you choose — the reverse of
the casting direction above.

1. Open **Settings** (tray icon → *Settings…*), find the **Media folders** card.
2. **Add folder** picks a directory; every video and audio file below it
   (recursively, capped at 10 levels / 20 000 items) becomes visible on the LAN.
3. **Remove** deletes the selected folder from the list. Both actions are saved
   immediately, so a running server picks the change up on the next request.

How it works:

| Piece | Detail |
| --- | --- |
| SSDP | Announces a `MediaServer:1` device (`ssdp:alive` every 2 min, answers `M-SEARCH` with `ST: ssdp:all` or the device/service types). |
| Description | `http://<lan-ip>:8200/desc.xml`, plus the `ContentDirectory` and `ConnectionManager` SCPDs. |
| Browse | `ContentDirectory:Browse` returns DIDL-Lite; folders map to `object.container.storageFolder`, videos/audio to `object.item.*`. |
| Media | `http://<lan-ip>:8200/media/<id>` with full `Range` support (206/416), so seeking works. Ids are stable FNV-1a hashes of the absolute path. |
| Port | First free port in `8200..8209`; the cast proxy keeps `8085-8094`. |
| Identity | A `media_server_uuid` is generated once and stored in `config.json`, so control points keep the same device after a restart. |

The catalogue is rebuilt automatically when the folder list changes or after
60 seconds, so files copied into a shared folder show up without restarting.
The setting lives in `config.json` (`media_folders`), next to the executable.

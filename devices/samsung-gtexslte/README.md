# Samsung Galaxy Tab A 7.0 (2016) LTE (`samsung-gtexslte` / SM-T285M)

- **SoC:** Spreadtrum SC9830i (4x Cortex-A7 @ 1.5 GHz, Mali-400 MP2 / Lima, 1.5 GiB LPDDR3)
- **Boot Mode:** Dual-boot via microSD (`mmcblk1p1`, `LABEL="cheip_root"`, `ext4`, 57.2 GiB) launched from Samsung `RECOVERY` (`mmcblk0p21`, `recovery_cheip_v96.img`) with mainline kernel `6.18.64-gtexslte-v96-cheip`, keeping stock Android untouched and read-only on eMMC (`mmcblk0p20`/`p25`/`p27`).
- **Required Kernel & DTS Patches (`kernel/`):**
  - `0001-mmc-sdhci-sprd-sc9830-no-hispd-on-sd.patch`: restrict `SDHCI_QUIRK_NO_HISPD_BIT` to eMMC (`MMC_CAP2_NO_MMC`) so 48 MHz microSD avoids `HS` sector-0 I/O errors.
  - `0002-mmc-block-force-ro-emmc-only.patch`: limit `mmc_block.force_ro=1` to eMMC so `mmcblk1` stays read-write while `mmcblk0` stays locked read-only.
  - `0003-arm-dts-sprd-gtexslte-disable-wp-on-sd.patch`: set `disable-wp;` on `sd: mmc@20300000` (socket lacks mechanical write-protect pin).
- **Display & GPU:** Native `sc9830_drm` (`DISPC` + `MIPI-DSI`, BOE `S6D7AA0X11` 800x1280 rotated 180 deg, 59 Hz) + `lima` (`Mali-400 MP2` via `10-sprd-kmsro.conf`, Mesa 26.3.1 OpenGL ES 2.0, `cheip-shell` `linuxkms-skia-opengl` + `wayland-1`).
- **Connectivity, Audio, FM & Runtime:**
  - Wi-Fi + BT (`SC2331` Marlin via `marlin-download` + `/lib/firmware/*.bin` + `sprd-bluetooth` + `bluetoothd` + `bluealsad`).
  - Audio (`sc9830-sc2723` ALSA + `ucm/` HiFi profile) & FM Radio (`gtexslte-fmd` + `gtexslte-fm` via HCI `0xFC8C` + VBC I2S0).
  - `/dev/binderfs` mounted (`binder`, `hwbinder`, `vndbinder`) and OpenRC service `gtex-mainline-boot` (neutralizes Qualcomm Lumia scripts, tunes `lima` devfreq & thermal/charger).
- **Known Gaps & Required Tablet Adaptations in Cheip-OS `0.6.34`:**
  - `touch` (`CH3A`): `melfas,mip4_ts` (`/dev/input/event1`) and `libinput` detect touch (`caps=['TOUCH']`), but DTS `touchscreen-inverted-x/y` + `SLINT_KMS_ROTATION=180` vs `i-slint-backend-linuxkms/calloop_backend/input.rs` (`runtime_rotation()=NoRotation`) put display and touch 180 deg out of phase; requires `LIBINPUT_CALIBRATION_MATRIX` / DTS adjustment + `input.rs` base rotation fix.
  - `cheip-shell` Lumia assumptions (`CH3A`/`CH3B`): `keys.rs` omits tablet `Home`/`Back`/`Menu` (`sc9830-keypad`/`tm2-touchkey`); `system.rs` uses `"RX1 Digital"`, `kgsl-3d0`, `smbb-*`/`pm8226` instead of `sc9830-sc2723`, `lima`, `sm5701-charger`/`sc2723-fgu`; `ctl_settings.rs` uses Snapdragon `CPU_STEPS`.
  - `rotation` (`CH3B`): `lis2hh12` DT `mount-matrix` + `ctl_rotate.rs` 180-deg baseline offset.
  - `modem` (`CH4`): rebuild Alpine `ModemManager` with `sc9830` builtin plugin + test with active SIM.
  - `camera` (`CH5`): `libcamera` + Cheip-OS camera app integration over `/dev/video2`.
  - `suspend` (`CH6`): `sc9830_drm.panel_sleep=1` wake sequence & `s2idle` wakeup.

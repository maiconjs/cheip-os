# Motorola Backflip (`motorola-backflip`)

Motorola MB300 "motus": Qualcomm MSM7201A (ARM1176, 806 MHz, VFPv1, **no
NEON**), 256 MB RAM, 320x480 MDDI panel, Adreno 130 GPU, slide-out QWERTY
with a rear "minipad". AT&T/Telcel band variants share one board (the
"morrison" interconnect PCB in the stock board file).

256 MB RAM is below the 1 GB line in [PORTING.md](../../docs/PORTING.md):
Cheip OS runs (the shell is modest), but heavy web content does not. This
device is the proof that the GPU/UI story works on fixed-function hardware;
see [docs/GLES1-UI.md](../../docs/GLES1-UI.md).

## Status (bring-up, wip)

Works on mainline (7.4-rc2 + `htc-dream` branch) and verified over the
bring-up ssh channel: boot chain (U-Boot → zImage+DTB), fb0 panel,
timers/VIC, I2C bus, pcom clocks/regulators, ADP5588 keyboard (+Alt-layer
keymap), LIS331DLH accelerometer, AK8973 compass (3 live axes), bq27505
fuel gauge (V/A/SOC/temp), LM3535 backlight (adopted from U-Boot,
brightness live), USB gadget + dropbear.

WiFi: the whole SDIO stack works (power, mmci GPIO-routed card IRQ,
enumeration `02d0:0493`, b43 even reads the chip: 0x4325 rev 06, radio
2063) but mainline b43 stops at `UNSUPPORTED PHY` - upstream has no
LP-PHY tables for the 2063 radio. The shipping route is Broadcom
fullmac: **bcmdhd port** (dhd.ko + sdio-g-cdc-reclaim-wme.bin +
nvram.txt all exist in the stock update zips). Tracked here; BT =
BCM4325D1 hcd + hci_ll (dream-side path).

To write (constants live in `device.json` notes + the board dts TODO
block): key08 (touch + flip), minipad, SFH7743 proximity, LM3535
backlight/ALS, bq27505 fuel gauge, MT9P012 camera (needs the MSM camera
mux first).

## Kernel

`kernel/` carries the motus-specific patches on top of the shared
MSM7201A platform work (`htc-dream` branch of the Dream's
`linux-mainline` tree):

- `0001-iio-magnetometer-add-ak8973-driver.patch` — new AK8973 IIO
  driver + binding, protocol from the stock `drivers/misc/akm8973.c`
- `0002-wireless-b43-BCM4325-sdio-id.patch` — b43 SDIO match entry for
  the Backflip's combo chip (b43 already has the 4325 LP-PHY)
- `0003-arm-dts-qcom-motus-board-sensors-wifi.patch` — board DTS:
  keyboard, accel (+ mount-matrix), compass, sdc2/WiFi pwrseq; a
  comment block carries the constants for the drivers still to come
  (key08 touch + flip slider, SFH7743, LM3535, bq27505, MT9P012)
- `config-additions` — IIO sensors + b43 for the device defconfig

Base caveat while the Dream port is unmerged: 0003's DTB line
(`qcom-msm7201a-motorola-motus.dtb`) and the `qcom-msm7201a.dtsi` it
includes come from the Dream's platform patch set; apply these on top.
Development tree (build + on-device notes):
the maintainer's decomp tree (ask for it in the issue; it is not published as a repo): `backflip/NOTES.md` and `dream-mainline/linux-mainline` (`htc-dream` branch);
`backflip/mainline/build.sh` packages the `motus-mainline.img` boot
image (appended DTB, modules + dropbear SSH in the initramfs,
`root@192.168.0.202` over the USB cable).

## Firmware

Not redistributable — pull from the device (`adb shell`):

- WiFi b43 firmware: cut from a Broadcom fullmac release with
  `b43-fwcutter` (the phone's own
  `/system/etc/wifi/sdio-g-cdc-reclaim-wme.bin` is fullmac-only and
  unusable for b43); the board's `nvram.txt` (PA trims, RSSI) comes off
  the phone and belongs in `firmware/` once its licensing is settled.
- modem/DSP: the AMSS blobs are needed for calls/SMS/audio routing;
  extraction path documented in the decomp tree (`radio/`, `dsp/`).

## Install

U-Boot (`backflip-uboot` in the decomp tree) chainloads from the microSD
or the recovery partition; the stock fastboot never enumerates USB, so
plan for `dd` of `boot-mainline` images as root or the U-Boot menu. Full
steps once the update plumbing per device exists (see `install.json`, to
be written).

## Keyboard layers (`motus.kmap`)

The DT keymap emits PC keycodes, so letters work by default. The
Backflip has no number row: digits and specials are the keyboard's
Alt layer (Android resolves it from `adp5588_motus.kcm.bin`; columns
decoded in `motus.kmap`'s header: sym = printed alt, func = alt+shift).
The bring-up initramfs loads it with `keymap-load` (same mechanism as
the Dream); once the shell runs, the same table has to reach evdev
users (xkb option or the shell's key handling) - tracked for Phase 3.

### WiFi: bcm4325 PLL/chipaccess fix (`0008`)

b43 failed `b43_validate_chipaccess` on most cold boots. Three things
were wrong or missing:

1. ssb programmed the BBPLL for a fallback 15.36 MHz crystal (it only
   reads `xtalfreq` from NVRAM on router buses) while the module's own
   nvram says 38.4 MHz. New `ssb.xtalfreq=<kHz>` module parameter;
   bring-up runs `modprobe ssb xtalfreq=38400` before b43.
2. The PMU_CTL write needs verification: a first attempt can be lost
   while the backplane is unstable, so it is retried until XTALFREQ
   reads back as programmed.
3. The real chipaccess killer: after a cold PLL program the backplane
   needs an unexpectedly long settle before SHM works. Instrumented
   measurements: 20 ms fail, 100 ms fail, 250 ms pass, 2 s pass. The
   HAVEHT/PMU_STAT status bits never report the transition on the 4325,
   so `ssb.pll_settle_ms` (default 2000) sleeps unconditionally after
   programming. Warm re-inits early-return and do not pay the delay.

Verified live with a card power-cycle: first probe passes chipaccess
and `wlan0` appears.

On a true cold boot the backplane can still need longer than the settle
(the HTC Dream has the same quirk). The init therefore retries the
*SDIO function* probe in the background until **wlan0** appears: the
card keeps power, ssb sees XTALFREQ already programmed and early-returns,
so no new PLL program is involved and b43 comes up within a minute or
two. The loop stops as soon as the interface exists - the phyN number
keeps increasing across failed probes, so watching phy0 would rebind
and destroy the working interface.

### Input: touchscreen, proximity, capacitive-button backlight

- **`0009` Key08/Q5100 touchscreen** (i2c `0x11`, INT gpio 41 level-low,
  reset gpio 84). The chip runs its own firmware and pushes 6-byte
  messages; the driver ports the vendor decode (10-bit positions in
  bytes 2-5, axes transposed/inverted versus the 320x480 portrait
  panel) to a single-pointer input device, with the rear "minipad"
  trackpad left to its own driver. Validated on hardware: center tap
  reports (163,228), corner taps land in the corners, releases emit
  `BTN_TOUCH 0`.
- **`0010` SFH7743 proximity** (not on i2c): enable gpio 16, latched
  presence gpio 29 with a pull-up (the stock kernel notes P3A needs
  it), both edges as IRQ, exposed as `SW_FRONT_PROXIMITY`. Also adds
  the `PCOM_PM_MPP_CONFIG_I_SINK` opcode (100) to the proc_comm header.
- **`0007` (updated) button backlight**: the four capacitive keys are
  PMIC MPP7 used as an analog current sink (proc_comm opcode 100, mpp
  id 6, `(level << 16) | switch`, 0-7 = 5-40 mA) on the shared 5.0 V
  boost rail. The driver now owns that rail with a usage mask shared
  with the keyboard backlight and defaults the buttons to the 5 mA
  step (10 mA was verified but too bright).


### Charging (`0011`)

The PM7500 charger is owned by the modem; Linux cannot switch it. On
the Backflip the modem's HTC-battery service is absent, and its charger
RPC service (prog `0x3000001a`) advertises version **`0x00010002`**, so
a fixed-version connect fails - `ONCRPC_VERS_ANY` finds it. More
importantly the modem does not notice a cable by itself: without the
notifications it measured -191 mA while sitting on a PC USB port.

`motorola,msm7x01-charger` exposes a `cable` attribute (usb/wall/none);
init sets it every 5 s from the UDC state: `configured`/`addressed`/
`default` (a host enumerated us) -> usb (500 mA); `powered`/`attached`
(VBUS without enumeration) -> wall (1500 mA after two ticks so a PC is
never asked for wall current while enumerating); otherwise none. The
g_cdc `usb0` interface survives an unplug, so it is *not* a usable
cable signal. The driver only talks to the modem when the state
changes.

Verified live: -198 mA -> **+293 mA**, `bq27505 status=Charging` on a
PC port. The modem is not ready for a cable announcement immediately
after boot: a connect at 63 s is accepted but never charges, while the
same connect at ~230 s works. Init therefore waits 240 s after boot
before the first announcement, and the driver re-asserts the state
every 30 s so a slightly-early connect is retried once the modem's
battery state machine is up.


### Camera flash / torch (`0007`)

The flash LED is on the PM7500: a fine-grained LCD current source for
torch (proc 16, type 0, 0-15 = 0-150 mA) and a coarse flash source
(proc 17, 40 mA steps up to 350 mA), both on the shared 5.0 V boost
rail. Burst mode also asserts the strobe line on gpio 76 and is capped
at 500 ms (the stock driver's safety limit). The same driver now
exports `flashlight` (torch, steady) and `flash` (500 ms burst) LED
classes next to the keyboard/button backlights, sharing the boost rail
through the usage mask.

Verified on hardware: torch steady at 50 %, burst visibly brighter and
auto-clears to 0.


### Camera sensor probe (`0012`)

The Backflip's camera is a Micron MT9P012 5 MP Bayer sensor on the
parallel interface into the MSM7x01 VFE (gpios 2-15, MCLK on gpio 15),
i2c address `0x36`, PWDN gpio 98, RST gpio 99 and a dedicated gp1 2.8 V
rail. `mt9p012` powers it up (vreg gp1 via proc_comm, PWDN 0->1, RST
0->1, 24 MHz MCLK from PCOM_VFE_CLK), writes the image-part reset
register and reads the model id. Verified on hardware: the sensor
reports **0x2803** (MT9P012 rev 3; the vendor constant is 0x2800) and
binds. Actual capture still needs the VFE7x host driver, which does not
exist upstream and is the next piece.


### aDSP (QDSP5) node

The aDSP window (`0xac000000`, IRQ 23, VFE/VDC clocks) is now described
for motus, matching the Dream.  The shared staging QDSP5 driver binds
and reports `aDSP at 0xac000000-0xaccfffff, pmem_adsp 0x02800000+0x800000`.
It is deliberately **not** auto-loaded by init (its probe can block
before the USB gadget comes up); load `qcom-qdsp5` after boot when the
camera/audio stack needs it.  The camera capture path is the DSP's
VFETASK/QCAMTASK relay.


### aDSP camera tasks (`0013`)

The stock VFE7x driver is a relay to the aDSP. `msm_adsp_get("QCAMTASK")`
failed with `-113` because the staging port requests the AMSS-specific
RPC version hash `0x71d1094b` while the Backflip's AMSS advertises a
different one. The fix is the same as the charger's: fall back to
`ONCRPC_VERS_ANY` when the exact version is not advertised. With it both
`QCAMTASK` and `VFETASK` register and open, so the DSP capture path is
available.


### Current state (2026-12-07)

Working on hardware:
display/fbcon (landscape), LM3535 backlight, ADP5588 keyboard + Alt
layer, capacitive buttons (5 mA) and keyboard backlight, Key08 touch,
SFH7743 proximity, LIS331DLH accel, AK8973 compass, bq27505 gauge,
BCM4325 WiFi (with the cold-boot re-probe loop), modem-owned charging
(PC 500 mA / wall 1500 mA), camera torch/burst, MT9P012 probe, and the
aDSP (which registers and opens the camera `QCAMTASK`/`VFETASK` tasks).

Remaining, in order:
1. **Camera capture**: replay the captured VFE sequence through the
   aDSP, expose a raw frame, then V4L2.  The stock Android trace and a
   replayable header are in `camera/`, with the design in
   `camera/README.md`.
2. **Deep sleep**: low clock mode and GPU resting state.
3. **Bluetooth**.
4. **Sound**: new speaker routing (not the Dream's).
GPU (Android adreno130 mesa driver) and the aDSP driver (shared with
the Dream) are reusable.

Known TODO: the 240 s wait before the first charger announcement is
conservative; the modem needs a few minutes after boot before it
accepts one.  Worth bisecting lower later.

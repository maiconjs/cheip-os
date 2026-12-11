# Camera (Motorola Backflip / MSM7201A) — state & plan

## Hardware
- **Sensor**: Micron/Aptina MT9P012, 5 MP Bayer, i2c `0x36`
  (16-bit registers), parallel output on gpios 2–14, MCLK gpio 15
  (function alt1, 24 MHz from `PCOM_VFE_CLK`), PWDN gpio 98, RST gpio 99,
  and its own **gp1** rail at 2.8 V (proc_comm vreg id 8).
- **Host**: MSM7x01 VFE. Register block `0xAA500000` (`MSM_MDC_PHYS`),
  clocks `PCOM_VFE_CLK` / `PCOM_vfe_mdc_clk`, parallel CAMIF.
- **aDSP**: the stock VFE7x driver is only a relay: it sends VFE
  command packets to the aDSP (`VFETASK`) and receives events. There is
  no register-level VFE driver in the stock kernel.

## What is already done (patches)
- `0012` — MT9P012 probe: power (gp1 2.8 V), PWDN/RST, 24 MHz MCLK,
  image-part reset, model-id read. Verified: **0x2803 (rev 3)**.
- `0013` — aDSP camera tasks. `msm_adsp_get("QCAMTASK"/"VFETASK")`
  returned `-113` because the staging driver requested the AMSS hash
  version `0x71d1094b`; the Backflip advertises another. Falling back to
  `ONCRPC_VERS_ANY` makes both tasks register and open. (Same class of
  bug as the charger RPC.)
- `0003` — DTS: camera node (i2c 0x36, reset/PWDN, MCLK), camera pinctrl,
  aDSP node (`0xac000000`, IRQ 23, VFE/VDC clocks, pmem `0x02800000`),
  flash strobe gpio.
- `0007` — camera flashlight/burst (PM7500 torches). Verified.

## Stock Android VFE trace (captured)
`camera/backflip_vfe_trace.log` is a captured ioctl trace of the stock
MT9P012 preview pipeline (rooted Gingerbread mediaserver + an ioctl
interposer following `CONFIG_VFE -> vfe_cmd_7k -> payload`).
`camera/backflip_vfe_seq.h` is the same sequence as a replayable C
table: **29 commands** — queue 25 (`vfeCommandQueue`) ×23 including two
1032-byte gamma tables and a 520-byte rolloff, queue 26
(`vfeCommandScaleQueue`) ×2 (292/40), queue 27
(`vfeCommandTableQueue`) ×4 (168/520/60/40). The trace also contains the
sensor config ioctls (nr 21), pmem registrations (nr 2), AXI config
(nr 16) and the stats/frame ioctls.

## Replay driver (next)
1. Camera clocks + pins: enable `PCOM_VFE_CLK` (24 MHz) and the VFE
   clocks; apply the camera pinctrl state (gpios 2–15 alt1).
2. Sensor mode: write the MT9P012 register table for the preview mode
   (the trace's nr-21 ioctls / the vendor `mt9p012_reg.c` tables).
3. Buffers: allocate output2 frames from the aDSP `pmem_adsp` pool
   (the staging QDSP5 driver exposes it), patch their physical addresses
   into the AXI config + frame-release commands.
4. `msm_adsp_get("VFETASK")`/`("QCAMTASK")`, `msm_adsp_enable`, then
   `msm_adsp_write(module, 25|26|27, cmd, len)` replaying the sequence.
5. Event loop: frame-done event -> dequeue buffer -> ack
   (`CMD_FRAME_BUF_RELEASE` / output ack) -> next buffer.
6. Expose one raw frame through a char device first; V4L2 after.

The trace's buffer-address fields are in the AXI/frame commands of
lengths 60/32/40; they must be patched at replay time (the stock values
are the stock pmem addresses).

## Notes
- The tracer crashed mediaserver once while reading unvalidated target
  pointers; the maps-guarded version captured the preview sequence but
  mediaserver still segfaulted later (root/mediaserver interaction).
  Only the preview sequence was captured; a snapshot sequence can be
  captured with the same tool if needed (restart mediaserver, run the
  camera app, tap the shutter).
- The aDSP QDSP5 driver must be loaded (manually on mainline, after USB)
  for the camera; it is deliberately not in the boot init because its
  probe can block before the USB gadget.

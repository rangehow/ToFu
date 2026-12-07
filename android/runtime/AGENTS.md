# Runtime image builder guidance

`android/runtime/` holds the local kernel's rootfs pins (`pins.json`) and
guest payload (`payload/bin/tofu-local-kernel`). Its `README.md` is the
producer half of the runtime contract (the Android installer and proot lane
consume it): update `README.md` in the same commit as any change to archive
names, `index.json`, `.manifest.json`, the on-device layout, or the guest entry.

- `pins.json` pins deterministic image inputs; review its diff carefully.
- Builds must stay byte-identical for the same inputs. Anything that records
  the build host (paths, times, host environment) is a defect, not noise.
- Verification: `cargo test --locked --offline -p tofu-xtask` (Android proot
  packaging helpers in `packages/tofu-xtask/src/android_proot.rs`) and the runtime
  artifact/host-boot verification steps in `android/runtime/README.md`. The
  Gradle tiers in `android/AGENTS.md` do not cover this directory.

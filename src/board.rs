//! What a system image expects of the machine it runs on. That changed a lot between Android versions.

use std::fs::File;
use std::path::Path;

use crate::gfxstream::GuestGraphics;
use crate::storage::find;

#[derive(Clone, Debug, PartialEq)]
pub struct Board {
    pub api: u32,
    pub graphics: GuestGraphics,
    pub tv: bool,
    /// Android takes its fifth disk for an SD card and wants to format it.
    pub fifth_disk_is_card: bool,
}

/// The slots on the virtio bus that disks sit in. Linux names them `vda`, `vdb`, … in this order.
pub const DISK_SLOTS: [u32; 5] = [31, 30, 29, 28, 27];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Disk {
    System,
    Vendor,
    /// The key that `/data` is encrypted with.
    Metadata,
    UserData,
    Cache,
}

impl Board {
    /// Looks at the image's own description. Without one it is taken for a current Android.
    pub fn of(image: Option<&Path>) -> Board {
        let props = image.and_then(|dir| std::fs::read_to_string(dir.join("source.properties")).ok()).unwrap_or_default();
        let api = props.lines().find_map(|l| l.strip_prefix("AndroidVersion.ApiLevel="));
        // Previews are called things like 37.2.
        let api = api.and_then(|v| v.trim().split('.').next()?.parse().ok()).unwrap_or(37);
        let vendor_has = |what: &[u8]| image.is_some_and(|dir| has(&dir.join("vendor.img"), what));
        let virtio_gpu = api >= 37 || vendor_has(b"mapper.minigbm");
        Board {
            api,
            tv: props.lines().any(|l| l.starts_with("SystemImage.TagId=") && l.contains("tv")),
            graphics: if virtio_gpu { GuestGraphics::VirtioGpu } else { GuestGraphics::GoldfishPipe },
            fifth_disk_is_card: api >= 29 && vendor_has(b"/block/vde "),
        }
    }

    /// The screen's width and height, with what was not asked for filled in. A TV's interface crashes on an upright
    /// screen, over and over, so that is refused.
    pub fn screen(&self, width: u32, height: u32) -> Result<(u32, u32), String> {
        let usual = if self.tv { (1920, 1080) } else { (720, 1280) };
        let or = |asked, usual| if asked == 0 { usual } else { asked };
        let (width, height) = (or(width, usual.0), or(height, usual.1));
        match self.tv && width < height {
            true => Err(format!("Android TV needs a wide screen, not {width} x {height}")),
            false => Ok((width, height)),
        }
    }

    /// Whether Android reads its settings from a block behind the ramdisk rather than the kernel's command line.
    pub fn bootconfig(&self) -> bool {
        self.api >= 31
    }

    /// Whether Android 9 boots straight from the system disk, without a ramdisk.
    pub fn system_as_root(&self) -> bool {
        self.api == 28
    }

    /// Linux 3.18 only knows virtio from before its standard.
    pub fn legacy_virtio(&self) -> bool {
        self.api < 26
    }

    pub fn virtio_input(&self) -> bool {
        self.api >= 28
    }

    pub fn vsock(&self) -> bool {
        self.api >= 30
    }

    /// Whether pictures are kept in memory of the Mac when Android talks to it over the pipe.
    pub fn shares_address_space(&self) -> bool {
        self.api >= 29
    }

    pub fn virtio_sound(&self) -> bool {
        self.api >= 31
    }

    /// Whether Android plays its own Wi-Fi access point and only needs a network card behind it.
    pub fn simulates_wifi(&self) -> bool {
        (28..31).contains(&self.api)
    }

    pub fn virtio_wifi(&self) -> bool {
        self.api >= 31
    }

    /// Whether Android says when it has booted. Before 14 it does so seconds late or not at all, and has to be asked.
    pub fn reports_boot(&self) -> bool {
        self.api >= 34
    }

    /// File system features for new disks, on top of or without the usual ones. The encryption in Android 9 loses data
    /// on newer kinds of file systems, and Linux 3.18 cannot check them.
    pub fn disk_features(&self) -> &'static str {
        match self.api {
            30.. => "encrypt,quota,verity",
            28.. => "encrypt,quota,uninit_bg,^64bit,^metadata_csum,^flex_bg,^orphan_file",
            _ => "uninit_bg,^64bit,^metadata_csum,^flex_bg,^orphan_file",
        }
    }

    /// Something for Android to read differently on its vendor disk.
    ///
    /// Android 9 insists on encrypting `/data`, with a password that everybody knows. It has to restart its screen for
    /// that, and never does so within 5 seconds of the last start. Without, it starts in half the time.
    pub fn vendor_changes(&self) -> Option<(&'static [u8], &'static [u8])> {
        (28..30).contains(&self.api).then_some((
            b"forceencrypt=/dev/block/vdd,reservedsize=128M\n",
            b"encryptable=/dev/block/vdd,reservedsize=128M \n",
        ))
    }

    /// Files to add to the ramdisk.
    ///
    /// Android 7 starts so fast here that the battery daemon asks for the list of services before there is one, then
    /// sleeps for a second and comes too late. Android crashes over that and tries again 5 seconds later.
    pub fn ramdisk_additions(&self) -> &'static [(&'static str, &'static str)] {
        match self.api {
            ..26 => &[("odm/etc/init/droidvm.rc", "on post-fs\n    start servicemanager\n")],
            _ => &[],
        }
    }

    pub fn cache_features(&self) -> &'static str {
        match self.api {
            30.. => "",
            _ => "uninit_bg,^64bit,^metadata_csum,^flex_bg,^orphan_file",
        }
    }

    /// The disks in the order the image's own list of file systems names them.
    pub fn disks(&self) -> &'static [Disk] {
        use Disk::*;
        match self.api {
            29.. if self.fifth_disk_is_card => &[Vendor, Metadata, UserData, System],
            29.. => &[Vendor, Metadata, UserData, Cache, System],
            _ => &[System, Cache, UserData, Metadata, Vendor],
        }
    }
}

fn has(path: &Path, what: &[u8]) -> bool {
    File::open(path).is_ok_and(|file| find(&file, what).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_of_an_image() {
        let dir = std::env::temp_dir().join(format!("droidvm-board-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |api: &str, vendor: &[u8]| {
            std::fs::write(dir.join("source.properties"), format!("Pkg.Desc=x\nAndroidVersion.ApiLevel={api}\n")).unwrap();
            std::fs::write(dir.join("vendor.img"), vendor).unwrap();
            Board::of(Some(&dir))
        };
        assert_eq!(write("37.2", b"-"), Board { api: 37, graphics: GuestGraphics::VirtioGpu, tv: false, fifth_disk_is_card: false });
        assert_eq!(write("28", b"-"), Board { api: 28, graphics: GuestGraphics::GoldfishPipe, tv: false, fifth_disk_is_card: false });
        assert_eq!(write("34", b"..mapper.minigbm.so..").graphics, GuestGraphics::VirtioGpu);
        assert_eq!(write("33", b"/devices/*/block/vde auto").disks().len(), 4);
        assert_eq!(Board::of(None).api, 37);
        assert_eq!(Board::of(None).screen(0, 0), Ok((720, 1280)));
        let tv = write("33\nSystemImage.TagId=android-tv", b"-");
        assert!(tv.tv && tv.screen(0, 0) == Ok((1920, 1080)) && tv.screen(1280, 720).is_ok() && tv.screen(720, 1280).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

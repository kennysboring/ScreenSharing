//! Which graphics card encodes, and whether it may on this kernel, found out before anything is
//! opened: only from what the kernel says of each card in `/sys`, never from the card's driver for
//! video.
//!
//! H.264 encode hangs the VCE, the block of AMD cards up to 2018, on some kernels (see [`kernel`]).
//! The list of accepted kernels is for these cards, and for the AMD ones that cannot be told: AMD
//! cards with a VCN, which came after it, and Intel's do not depend on it.
//!
//! The card is chosen here ([`Card::find`]) and opened by its own path: libva by itself takes the
//! first that works, which could be another than the one that was checked.

use crate::kernel::{self, KernelCheck};
use std::{
    fmt, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const AMD: u16 = 0x1002;
const INTEL: u16 = 0x8086;
const NVIDIA: u16 = 0x10de;

/// The AMD cards that are known, embedded at build time: the only list.
const AMD_CARDS_FILE: &str = include_str!("../amd-cards.txt");

/// The names, in sysfs, of the blocks a card is made of (`soc15_hw_ip.h`). VCN's is also that of
/// the UVD before it, which always came with a VCE.
const VCN_BLOCK: &str = "12";
const VCE_BLOCK: &str = "32";

/// What the errors of a card that cannot encode H.264, although it was not known before, say.
pub const NO_ENCODER: &str = "the driver has no H.264 Constrained Baseline encoder";
pub const NO_DISPLAY: &str = "could not open a VA-API display";

/// Whether an error, of the encoder or of who opened it, is that the card does not serve.
pub fn is_of_the_card(error: &str) -> bool {
    error.contains(NO_ENCODER) || error.contains(NO_DISPLAY)
}

/// What encodes video on a card that may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// AMD's up to 2018: only on the accepted kernels
    Vce,
    /// AMD's after that
    Vcn,
    /// An AMD card that neither the list nor the kernel tells: as if with a VCE
    UnknownAmd,
    Intel,
}

/// The card that will encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// `/dev/dri/renderD128`
    pub node: PathBuf,
    pub vendor: u16,
    pub device: u16,
    pub block: Block,
}

/// Why nothing may encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No card here is one that can be used
    Unsupported(String),
    /// Which one would be used cannot be told
    Unclear(String),
    /// Not on this kernel
    Kernel(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Unsupported(why) | Self::Unclear(why) | Self::Kernel(why)) = self;
        f.write_str(why)
    }
}

impl std::error::Error for Refusal {}

impl fmt::Display for Card {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let block = match self.block {
            Block::Vce => "AMD with a VCE",
            Block::Vcn => "AMD with a VCN",
            Block::UnknownAmd => "AMD, not known: as if with a VCE",
            Block::Intel => "Intel",
        };
        let node = self.node.file_name().unwrap_or_default().to_string_lossy();
        write!(
            f,
            "{:04x}:{:04x} ({block}), {node}",
            self.vendor, self.device
        )
    }
}

impl Card {
    /// The card that will encode: of the ones that can, the first by its node's number, as libva
    /// goes. Only `/sys` is read.
    pub fn find() -> Result<Self, Refusal> {
        find_in(&Places {
            nodes: Path::new("/dev/dri"),
            cards: Path::new("/sys/class/drm"),
            number: &|node| Ok(fs::metadata(node)?.rdev()),
        })
    }

    /// Whether it may encode on the kernel of this `release`, which only some cards depend on.
    /// `None`: this one does not.
    pub fn check_kernel(
        &self,
        release: impl FnOnce() -> io::Result<String>,
        allow_unsafe: bool,
    ) -> Result<Option<KernelCheck>, Refusal> {
        if matches!(self.block, Block::Vcn | Block::Intel) {
            return Ok(None);
        }
        let release = release().map_err(|e| Refusal::Kernel(format!("kernel release: {e}")))?;
        match kernel::check_encode_kernel(&release, allow_unsafe) {
            Ok(check) => Ok(Some(check)),
            Err(why) if self.block == Block::UnknownAmd => Err(Refusal::Kernel(format!(
                "the graphics card {:04x}:{:04x} is an AMD one that is not known here, so it \
                 follows the list of the ones with a VCE: {why}",
                self.vendor, self.device
            ))),
            Err(why) => Err(Refusal::Kernel(why)),
        }
    }

    /// Opens it, and no other.
    #[cfg(feature = "vaapi")]
    pub fn open(&self) -> Result<std::rc::Rc<libva::Display>, crate::Error> {
        libva::Display::open_drm_display(&self.node)
            .map_err(|e| format!("{NO_DISPLAY} on the graphics card {self}: {e:?}").into())
    }
}

/// Where the system tells of its cards, or a test does.
struct Places<'a> {
    /// `/dev/dri`
    nodes: &'a Path,
    /// `/sys/class/drm`
    cards: &'a Path,
    /// The device number of a node
    number: &'a dyn Fn(&Path) -> io::Result<u64>,
}

/// What a node is of.
enum Found {
    Usable(Card),
    /// Its name, for the refusal
    Useless(String),
}

fn find_in(places: &Places) -> Result<Card, Refusal> {
    let unclear = |why: String| {
        Refusal::Unclear(format!(
            "it cannot be told which graphics card would encode: {why}. Nothing was opened"
        ))
    };
    let mut nodes = match fs::read_dir(places.nodes) {
        Ok(entries) => {
            let mut nodes = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| unclear(format!("reading the cards: {e}")))?;
                let name = entry.file_name();
                let number = name.to_str().and_then(|name| name.strip_prefix("renderD"));
                if let Some(Ok(number)) = number.map(str::parse::<u32>) {
                    nodes.push((number, entry.path()));
                }
            }
            nodes
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(unclear(format!("{}: {e}", places.nodes.display()))),
    };
    nodes.sort();
    let mut useless = Vec::new();
    for (number, node) in nodes {
        // One that is not known may be the one, so none after it is taken in its place
        match look(places, number, node).map_err(unclear)? {
            Found::Usable(card) => return Ok(card),
            Found::Useless(name) => useless.push(name),
        }
    }
    let there = if useless.is_empty() {
        "no graphics card that programs can use was found".to_owned()
    } else {
        format!("found: {}", useless.join(", "))
    };
    Err(Refusal::Unsupported(format!(
        "no graphics card here can be used to encode H.264 yet: only AMD's and Intel's with an \
         encoder ({there}). Nothing was opened"
    )))
}

fn look(places: &Places, number: u32, node: PathBuf) -> Result<Found, String> {
    let name = format!("renderD{number}");
    let entry = places.cards.join(&name);
    let read = |file: &str| {
        let text = fs::read_to_string(entry.join(file));
        text.map(|text| text.trim().to_owned())
            .map_err(|e| format!("{name}: {file}: {e}"))
    };
    // The one in /dev is the one in /sys, whatever they are called
    let opened = (places.number)(&node).map_err(|e| format!("{name}: {e}"))?;
    let (major, minor) = (major_of(opened), minor_of(opened));
    if read("dev")? != format!("{major}:{minor}") {
        return Err(format!("{name} is one device in /dev and another in /sys"));
    }
    let bus = fs::canonicalize(entry.join("device/subsystem"))
        .map_err(|e| format!("{name}: device/subsystem: {e}"))?;
    if bus.file_name().is_none_or(|bus| bus != "pci") {
        // A virtual one, or of a board that is not a PC
        return Ok(Found::Useless(format!("{name}, not on PCI")));
    }
    let id = |file: &str| {
        let text = read(file)?;
        let digits = text.strip_prefix("0x").unwrap_or(&text);
        u16::from_str_radix(digits, 16).map_err(|_| format!("{name}: {file} is not a PCI id"))
    };
    let (vendor, device) = (id("device/vendor")?, id("device/device")?);
    let block = match vendor {
        AMD => amd_block(device, &entry.join("device/ip_discovery/die")),
        INTEL => Some(Block::Intel),
        _ => None,
    };
    Ok(match block {
        Some(block) => Found::Usable(Card {
            node,
            vendor,
            device,
            block,
        }),
        None => {
            let maker = match vendor {
                AMD => "AMD without an encoder",
                NVIDIA => "NVIDIA",
                _ => "another maker",
            };
            Found::Useless(format!("{vendor:04x}:{device:04x}, {maker}"))
        }
    })
}

/// The major and minor of a device number, as Linux keeps them in 64 bits (`makedev(3)`).
fn major_of(number: u64) -> u64 {
    (number >> 8 & 0xfff) | (number >> 32 & !0xfff)
}

fn minor_of(number: u64) -> u64 {
    (number & 0xff) | (number >> 12 & 0xffff_ff00)
}

/// What encodes on an AMD card; `None`: nothing does. A VCE that either source tells of counts.
fn amd_block(device: u16, dies: &Path) -> Option<Block> {
    let told = blocks_told(dies);
    match (listed(device), told) {
        (Some("vce"), _) | (_, Some(Block::Vce)) => Some(Block::Vce),
        (Some("vcn"), _) => Some(Block::Vcn),
        (Some("none"), _) => None,
        (_, Some(block)) => Some(block),
        (_, None) => Some(Block::UnknownAmd),
    }
}

/// The block of a card in the list, by its PCI device id.
fn listed(device: u16) -> Option<&'static str> {
    chips().find_map(|(block, _, ids)| {
        let mut ids = ids.split_whitespace();
        ids.any(|id| u16::from_str_radix(id, 16) == Ok(device))
            .then_some(block)
    })
}

/// The chips of the list: block, name, ids.
fn chips() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    let lines = AMD_CARDS_FILE.lines().map(str::trim);
    lines
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let (block, rest) = line.split_once(' ')?;
            let (name, ids) = rest.split_once(' ')?;
            Some((block, name, ids))
        })
}

/// What the kernel says a card is made of, for the ones that tell it themselves: all since 2019.
fn blocks_told(dies: &Path) -> Option<Block> {
    let mut vcn = false;
    for die in fs::read_dir(dies).ok()? {
        let die = die.ok()?.path();
        if die.join(VCE_BLOCK).exists() {
            return Some(Block::Vce);
        }
        vcn |= die.join(VCN_BLOCK).exists();
    }
    vcn.then_some(Block::Vcn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// `/dev/dri` and `/sys/class/drm` of a machine made up here.
    struct Machine(PathBuf);

    impl Machine {
        fn new(name: &str) -> Self {
            let folder = format!("gpu-test-{}-{name}", std::process::id());
            let machine = Self(std::env::temp_dir().join(folder));
            for dir in ["dev", "sys/class", "sys/bus/pci", "sys/bus/platform"] {
                fs::create_dir_all(machine.0.join(dir)).unwrap();
            }
            machine
        }

        /// A card on PCI, with what it is made of if it tells.
        fn with(self, number: u32, vendor: &str, device: &str, blocks: &[&str]) -> Self {
            let card = self.on("pci", number);
            fs::write(card.join("vendor"), format!("{vendor}\n")).unwrap();
            fs::write(card.join("device"), format!("{device}\n")).unwrap();
            for block in blocks {
                fs::create_dir_all(card.join("ip_discovery/die/0").join(block)).unwrap();
            }
            self
        }

        fn on(&self, bus: &str, number: u32) -> PathBuf {
            let card = self.0.join(format!("sys/devices/{number}"));
            fs::create_dir_all(&card).unwrap();
            symlink(self.0.join("sys/bus").join(bus), card.join("subsystem")).unwrap();
            let entry = self.0.join(format!("sys/class/renderD{number}"));
            fs::create_dir(&entry).unwrap();
            symlink(&card, entry.join("device")).unwrap();
            fs::write(entry.join("dev"), format!("226:{number}\n")).unwrap();
            fs::write(self.0.join(format!("dev/renderD{number}")), "").unwrap();
            // As there are beside it
            fs::write(self.0.join(format!("dev/card{}", number - 128)), "").unwrap();
            card
        }

        fn find(&self) -> Result<Card, Refusal> {
            find_in(&Places {
                nodes: &self.0.join("dev"),
                cards: &self.0.join("sys/class"),
                number: &|node| {
                    let name = node.file_name().unwrap().to_str().unwrap();
                    let number: u64 = name.strip_prefix("renderD").unwrap().parse().unwrap();
                    Ok(226 << 8 | number)
                },
            })
        }

        /// The number and the block of the card found.
        fn chosen(&self) -> (u32, Block) {
            let card = self.find().unwrap();
            let name = card.node.file_name().unwrap().to_str().unwrap();
            (name["renderD".len()..].parse().unwrap(), card.block)
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const RX_580: [&str; 2] = ["0x1002", "0x6fdf"];
    const BAD_KERNEL: &str = "7.3.8-arch1-1";

    fn on_kernel(card: &Card, release: &str, allow: bool) -> Result<Option<KernelCheck>, Refusal> {
        card.check_kernel(|| Ok(release.to_owned()), allow)
    }

    #[test]
    fn test_each_card_alone() {
        for (name, vendor, device, blocks, block) in [
            ("rx580", "0x1002", "0x6fdf", &[][..], Block::Vce),
            ("rx480", "0x1002", "0x67df", &[], Block::Vce),
            ("r9-290", "0x1002", "0x67b1", &[], Block::Vce),
            ("vega20", "0x1002", "0x66af", &["12", "32"], Block::Vce),
            ("raven", "0x1002", "0x15d8", &[], Block::Vcn),
            ("rx5700", "0x1002", "0x731f", &["12"], Block::Vcn),
            // After the list ends: RDNA 3, and one that does not exist yet
            ("rx7900", "0x1002", "0x744c", &["1", "12"], Block::Vcn),
            ("future", "0x1002", "0xfff0", &["12"], Block::Vcn),
            ("future-silent", "0x1002", "0xfff0", &[], Block::UnknownAmd),
            ("future-odd", "0x1002", "0xfff0", &["1"], Block::UnknownAmd),
            ("future-vce", "0x1002", "0xfff0", &["32"], Block::Vce),
            ("intel", "0x8086", "0x46a6", &[], Block::Intel),
        ] {
            let machine = Machine::new(name).with(128, vendor, device, blocks);
            assert_eq!(machine.chosen(), (128, block), "{name}");
        }
    }

    #[test]
    fn test_the_kernel_matters_only_where_it_may_hang() {
        let card = |block| Card {
            node: "/dev/dri/renderD128".into(),
            vendor: AMD,
            device: 0x6fdf,
            block,
        };
        let vce = card(Block::Vce);
        for release in ["6.18.60-1-lts", "7.3.7-arch1-1", BAD_KERNEL, ""] {
            for allow in [false, true] {
                // To the letter what it was for all cards before
                let before = kernel::check_encode_kernel(release, allow);
                let before = before.map(Some).map_err(Refusal::Kernel);
                assert_eq!(on_kernel(&vce, release, allow), before);
                let unknown = on_kernel(&card(Block::UnknownAmd), release, allow);
                assert_eq!(unknown.is_ok(), before.is_ok());
                for block in [Block::Vcn, Block::Intel] {
                    assert_eq!(on_kernel(&card(block), release, allow), Ok(None));
                }
            }
        }
        let why = on_kernel(&card(Block::UnknownAmd), BAD_KERNEL, false).unwrap_err();
        let why = why.to_string();
        assert!(why.contains("1002:6fdf is an AMD one that is not known"));
        assert!(why.contains("accepted: 6.18.*"), "{why}");
        // Without a release to read, only the ones that need it stop
        let unread = || Err(io::Error::other("no"));
        assert!(vce.check_kernel(unread, true).is_err());
        assert_eq!(card(Block::Vcn).check_kernel(unread, false), Ok(None));
    }

    #[test]
    fn test_with_two_cards_the_one_checked_is_the_one_opened() {
        let [amd, rx580] = RX_580;
        let (nvidia, intel) = (("0x10de", "0x2684"), ("0x8086", "0x46a6"));
        let two = |name, a: (&str, &str), b: (&str, &str)| {
            let machine = Machine::new(name);
            machine.with(128, a.0, a.1, &[]).with(129, b.0, b.1, &[])
        };
        let polaris = (amd, rx580);
        for (name, a, b, chosen) in [
            ("intel+polaris", intel, polaris, (128, Block::Intel)),
            ("polaris+intel", polaris, intel, (128, Block::Vce)),
            // The ones that cannot are passed over, and the lock is of the one that is left
            ("nvidia+polaris", nvidia, polaris, (129, Block::Vce)),
            ("polaris+nvidia", polaris, nvidia, (128, Block::Vce)),
            ("nvidia+intel", nvidia, intel, (129, Block::Intel)),
            (
                "oland+raven",
                (amd, "0x6611"),
                (amd, "0x15d8"),
                (129, Block::Vcn),
            ),
        ] {
            assert_eq!(two(name, a, b).chosen(), chosen, "{name}");
        }
        // By number, and not by name, nor stopping where one is missing
        let machine = Machine::new("order").with(1000, intel.0, intel.1, &[]);
        let machine = machine.with(130, amd, rx580, &[]);
        assert_eq!(machine.chosen(), (130, Block::Vce));
    }

    #[test]
    fn test_what_cannot_encode_is_said() {
        for (name, vendor, device, told) in [
            ("nvidia", "0x10de", "0x2684", "10de:2684, NVIDIA"),
            (
                "oland",
                "0x1002",
                "0x6611",
                "1002:6611, AMD without an encoder",
            ),
            (
                "navi24",
                "0x1002",
                "0x743f",
                "1002:743f, AMD without an encoder",
            ),
            ("vmware", "0x15ad", "0x0405", "15ad:0405, another maker"),
        ] {
            let machine = Machine::new(name).with(128, vendor, device, &["12"]);
            let Err(Refusal::Unsupported(why)) = machine.find() else {
                panic!("{name}");
            };
            assert!(why.contains(told), "{why}");
        }
        let machine = Machine::new("platform");
        machine.on("platform", 128);
        assert!(matches!(machine.find(), Err(Refusal::Unsupported(_))));
        let none = Machine::new("none");
        assert!(matches!(none.find(), Err(Refusal::Unsupported(_))));
        fs::remove_dir(none.0.join("dev")).unwrap();
        assert!(matches!(none.find(), Err(Refusal::Unsupported(_))));
    }

    /// Whatever is missing: not even the other card, which is fine, is taken.
    #[test]
    fn test_what_cannot_be_told_is_refused() {
        type Break = fn(&Path);
        let breaks: [(&str, Break); 6] = [
            ("no-sysfs", |sys| {
                fs::remove_dir_all(sys.join("class/renderD128")).unwrap();
            }),
            ("another", |sys| {
                fs::write(sys.join("class/renderD128/dev"), "226:129\n").unwrap();
            }),
            ("no-vendor", |sys| {
                fs::remove_file(sys.join("devices/128/vendor")).unwrap();
            }),
            ("no-device", |sys| {
                fs::remove_file(sys.join("devices/128/device")).unwrap();
            }),
            ("odd-id", |sys| {
                fs::write(sys.join("devices/128/device"), "what\n").unwrap();
            }),
            ("no-bus", |sys| {
                fs::remove_file(sys.join("devices/128/subsystem")).unwrap();
            }),
        ];
        for (name, break_it) in breaks {
            let machine = Machine::new(name).with(128, RX_580[0], RX_580[1], &[]);
            let machine = machine.with(129, "0x8086", "0x46a6", &[]);
            break_it(&machine.0.join("sys"));
            let found = machine.find();
            assert!(
                matches!(found, Err(Refusal::Unclear(_))),
                "{name}: {found:?}"
            );
        }
    }

    #[test]
    fn test_the_list_is_well_formed() {
        let mut all = Vec::new();
        for (block, name, ids) in chips() {
            assert!(["vce", "vcn", "none"].contains(&block), "{name}");
            for id in ids.split_whitespace() {
                all.push(u16::from_str_radix(id, 16).unwrap_or_else(|_| panic!("{name}: {id}")));
            }
        }
        let lines = AMD_CARDS_FILE.lines().filter(|line| !line.starts_with('#'));
        assert_eq!(chips().count(), lines.count(), "every line is read");
        let count = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), count, "no card twice");
        assert_eq!(listed(0x6fdf), Some("vce"));
    }

    #[test]
    fn test_device_numbers() {
        // makedev(226, 128), and one with both halves of each in use
        let number = 0xe280;
        assert_eq!((major_of(number), minor_of(number)), (226, 128));
        let number = 0x0000_1000_0010_0201;
        assert_eq!((major_of(number), minor_of(number)), (0x1002, 0x101));
    }
}

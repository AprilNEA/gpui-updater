//! When a mounted disk image counts as detached.
//!
//! `hdiutil detach -force` is not always obeyed. When another process has the
//! image's disk device open, it fails with `couldn't eject "diskN" - Resource
//! busy`, after it has already unmounted the volume. The image then stays
//! attached with no mount point, so a second detach by the mount point fails
//! with `No such file or directory`; only a detach by the device frees it.
//! So the images are listed with `hdiutil info -plist`, the image is found by
//! the file it was attached from, and each detach goes by the device that
//! listing names, never by one from an earlier listing: once the image is
//! gone, its device can already belong to another image.
//!
//! One listing shows what is attached, but not what is not: while other
//! images attach and detach, `hdiutil info` occasionally exits 0 listing only
//! some of them. So an image counts as gone only after [`ABSENT_LISTINGS`]
//! listings in a row leave it out.

use std::path::{Path, PathBuf};
use std::time::Duration;

use roxmltree::{Document, Node};

/// The pauses between detach attempts, each followed by a listing and, while
/// the image is still listed, another attempt. Each is longer than the last,
/// about 8 s in all, so a process that holds the disk device for a few
/// seconds is waited out.
pub(super) const PAUSES: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// How many listings in a row must leave an image out before it counts as
/// gone.
pub(super) const ABSENT_LISTINGS: usize = 3;

/// The pause before a listing that confirms an image is gone, or that checks
/// the attempt after the last of [`PAUSES`]. These pauses do not use up
/// [`PAUSES`].
pub(super) const CONFIRM_PAUSE: Duration = Duration::from_millis(100);

/// A disk image in an `hdiutil info -plist` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttachedImage {
    /// The file it was attached from (`image-path`). `hdiutil` keeps an
    /// absolute path as the attach spelled it, and resolves a relative one.
    pub(super) path: PathBuf,
    /// Its whole-disk device, such as `/dev/disk4`: the `dev-entry` of its
    /// first system entity. `None` while the image is still attaching.
    pub(super) device: Option<String>,
}

/// The images in `xml`, the output of `hdiutil info -plist`, or `None` when
/// it is not such a listing. Images listed without a file are left out.
pub(super) fn parse_info(xml: &str) -> Option<Vec<AttachedImage>> {
    let options = roxmltree::ParsingOptions {
        // The plist starts with Apple's DOCTYPE; roxmltree never fetches it.
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let doc = Document::parse_with_options(xml, options).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("plist") {
        return None;
    }
    let top = root.children().find(|n| n.has_tag_name("dict"))?;
    let images = value(top, "images").filter(|n| n.has_tag_name("array"))?;
    Some(
        images
            .children()
            .filter(|n| n.has_tag_name("dict"))
            .filter_map(|image| {
                let path = value(image, "image-path").and_then(|n| n.text())?;
                let device = value(image, "system-entities")
                    .and_then(|entities| entities.children().find(|n| n.has_tag_name("dict")))
                    .and_then(|first| value(first, "dev-entry"))
                    .and_then(|n| n.text())
                    .map(str::to_string);
                Some(AttachedImage {
                    path: PathBuf::from(path),
                    device,
                })
            })
            .collect(),
    )
}

/// The value element after `<key>{key}</key>` in a plist `<dict>`.
fn value<'a, 'input>(dict: Node<'a, 'input>, key: &str) -> Option<Node<'a, 'input>> {
    let mut entries = dict.children().filter(Node::is_element);
    while let Some(node) = entries.next() {
        if node.has_tag_name("key") && node.text() == Some(key) {
            return entries.next();
        }
    }
    None
}

/// The images in `listing` attached from one of `files`. `Path` equality
/// compares components, so `/var/folders/…/T//x.dmg`, as `hdiutil` keeps it,
/// matches `/var/folders/…/T/x.dmg`.
pub(super) fn attached_from(listing: Vec<AttachedImage>, files: &[PathBuf]) -> Vec<AttachedImage> {
    listing
        .into_iter()
        .filter(|image| files.contains(&image.path))
        .collect()
}

/// The paths `hdiutil` may name `dmg` by: as given, and with symlinks
/// resolved.
pub(super) fn names_of(dmg: &Path) -> Vec<PathBuf> {
    let mut names = vec![dmg.to_path_buf()];
    names.extend(dmg.canonicalize().ok().filter(|resolved| resolved != dmg));
    names
}

/// What to do after a listing.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Detach these devices, if any, then list again after `after`.
    ListAgain {
        detach: Vec<String>,
        after: Duration,
    },
    /// The image is gone: [`ABSENT_LISTINGS`] listings in a row left it out.
    Gone,
    /// The image is still listed after the attempt that follows the last of
    /// [`PAUSES`].
    Stuck,
}

/// The retries left while detaching one disk image, and how many listings in
/// a row have left it out.
#[derive(Debug)]
pub(super) struct Retries {
    pauses: std::array::IntoIter<Duration, 5>,
    /// Whether the attempt after the last pause has been made.
    last_tried: bool,
    absent: usize,
}

impl Retries {
    pub(super) fn new() -> Self {
        Self {
            pauses: PAUSES.into_iter(),
            last_tried: false,
            absent: 0,
        }
    }

    /// What `listed` calls for: the image's entries in the latest listing,
    /// or `None` when listing failed. An image listed without a device is
    /// still attaching, and is waited for like one whose detach was refused.
    /// So is one in a listing that failed.
    pub(super) fn next(&mut self, listed: Option<&[AttachedImage]>) -> Step {
        if listed.is_some_and(<[AttachedImage]>::is_empty) {
            self.absent += 1;
            return if self.absent >= ABSENT_LISTINGS {
                Step::Gone
            } else {
                Step::ListAgain {
                    detach: Vec::new(),
                    after: CONFIRM_PAUSE,
                }
            };
        }
        self.absent = 0;
        let after = match self.pauses.next() {
            Some(pause) => pause,
            None if !self.last_tried => {
                self.last_tried = true;
                CONFIRM_PAUSE
            }
            None => return Step::Stuck,
        };
        let detach = listed
            .unwrap_or_default()
            .iter()
            .filter_map(|image| image.device.clone())
            .collect();
        Step::ListAgain { detach, after }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ABSENT_LISTINGS, AttachedImage, CONFIRM_PAUSE, PAUSES, Retries, Step, attached_from,
        names_of, parse_info,
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    // Captured from `hdiutil info -plist` on macOS 27.2. Besides the system's
    // own image, `two-images` lists `app.dmg` on /dev/disk7 and `b.dmg` on
    // /dev/disk9; `attaching` lists `c.dmg` before its device shows.
    const TWO_IMAGES: &str = include_str!("../../tests/fixtures/hdiutil-info-two-images.plist");
    const ATTACHING: &str = include_str!("../../tests/fixtures/hdiutil-info-attaching.plist");
    const SYSTEM_ONLY: &str = include_str!("../../tests/fixtures/hdiutil-info-system-only.plist");

    const APP: &str = "/Users/lume/gp/cap/app.dmg";
    const B: &str = "/Users/lume/gp/cap/b.dmg";
    const C: &str = "/Users/lume/gp/cap/c.dmg";

    fn listed(xml: &str, dmg: &str) -> Vec<AttachedImage> {
        attached_from(parse_info(xml).unwrap(), &[PathBuf::from(dmg)])
    }

    /// What `Retries` asks for over `listings`, one per listing it takes
    /// (`None` for a failed one): the devices it detaches, and its pauses.
    fn run(listings: &[Option<Vec<AttachedImage>>]) -> (Vec<String>, Vec<Duration>, Step) {
        let mut retries = Retries::new();
        let (mut devices, mut pauses) = (Vec::new(), Vec::new());
        for listing in listings {
            match retries.next(listing.as_deref()) {
                Step::ListAgain { detach, after } => {
                    devices.extend(detach);
                    pauses.push(after);
                }
                end => return (devices, pauses, end),
            }
        }
        panic!("ran out of listings");
    }

    #[test]
    fn parses_every_image_with_its_whole_disk() {
        let images = parse_info(TWO_IMAGES).unwrap();
        assert_eq!(images.len(), 3);
        assert_eq!(images[0].device.as_deref(), Some("/dev/disk5"));
        assert_eq!(
            images[1..],
            [
                AttachedImage {
                    path: APP.into(),
                    device: Some("/dev/disk7".into()),
                },
                AttachedImage {
                    path: B.into(),
                    device: Some("/dev/disk9".into()),
                },
            ]
        );
    }

    #[test]
    fn an_image_still_attaching_has_no_device() {
        assert_eq!(
            listed(ATTACHING, C),
            [AttachedImage {
                path: C.into(),
                device: None,
            }]
        );
    }

    #[test]
    fn rejects_output_that_is_not_a_listing() {
        assert_eq!(parse_info(""), None);
        assert_eq!(parse_info("hdiutil: info failed"), None);
        assert_eq!(parse_info("<plist><dict></dict></plist>"), None);
        assert_eq!(
            parse_info("<plist><dict><key>images</key><array/></dict></plist>"),
            Some(Vec::new())
        );
    }

    #[test]
    fn finds_the_image_by_its_file() {
        assert_eq!(
            listed(TWO_IMAGES, B)[0].device.as_deref(),
            Some("/dev/disk9")
        );
        // hdiutil keeps an absolute path as the attach spelled it.
        assert_eq!(listed(TWO_IMAGES, "/Users/lume/gp//cap/b.dmg").len(), 1);
        assert_eq!(listed(TWO_IMAGES, "/Users/lume/gp/cap/b").len(), 0);
        assert_eq!(listed(SYSTEM_ONLY, B).len(), 0);
    }

    #[test]
    fn names_a_missing_file_as_given() {
        let dmg = Path::new("/nonexistent/update.dmg");
        assert_eq!(names_of(dmg), [dmg]);
    }

    #[cfg(unix)]
    #[test]
    fn names_a_file_behind_a_symlink_both_ways() {
        let work = tempfile::tempdir().unwrap();
        let real = work.path().canonicalize().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("update.dmg"), "").unwrap();
        let link = work.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let dmg = link.join("update.dmg");
        assert_eq!(names_of(&dmg), [dmg, real.join("update.dmg")]);
    }

    #[test]
    fn detaches_by_the_device_of_each_listing() {
        let (devices, pauses, end) = run(&[
            Some(listed(TWO_IMAGES, APP)),
            Some(Vec::new()),
            Some(Vec::new()),
            Some(Vec::new()),
        ]);
        assert_eq!(devices, ["/dev/disk7"]);
        assert_eq!(pauses, [PAUSES[0], CONFIRM_PAUSE, CONFIRM_PAUSE]);
        assert_eq!(end, Step::Gone);
    }

    #[test]
    fn a_reused_device_is_not_detached() {
        // `b.dmg`'s detach was refused while it held /dev/disk9; then it went,
        // and the next listing names /dev/disk9 for another image.
        let ours = "/Users/lume/gp/cap/ours.dmg";
        let before = TWO_IMAGES.replace(B, ours);
        let (devices, _, end) = run(&[
            Some(listed(&before, ours)),
            Some(listed(TWO_IMAGES, ours)),
            Some(listed(TWO_IMAGES, ours)),
            Some(listed(TWO_IMAGES, ours)),
        ]);
        assert_eq!(devices, ["/dev/disk9"]);
        assert_eq!(end, Step::Gone);
    }

    #[test]
    fn is_gone_only_after_listings_in_a_row_leave_it_out() {
        let short = Some(listed(SYSTEM_ONLY, APP));
        let attached = Some(listed(TWO_IMAGES, APP));
        let (devices, pauses, end) = run(&[
            attached.clone(),
            short.clone(),
            short.clone(),
            attached,
            short.clone(),
            short.clone(),
            short,
        ]);
        assert_eq!(devices, ["/dev/disk7", "/dev/disk7"]);
        assert_eq!(
            pauses,
            [
                PAUSES[0],
                CONFIRM_PAUSE,
                CONFIRM_PAUSE,
                PAUSES[1],
                CONFIRM_PAUSE,
                CONFIRM_PAUSE
            ]
        );
        assert_eq!(end, Step::Gone);
        assert_eq!(ABSENT_LISTINGS, 3);
    }

    #[test]
    fn tries_once_more_after_the_last_pause() {
        let attached = Some(listed(TWO_IMAGES, APP));
        let mut listings = vec![attached; PAUSES.len() + 1];
        listings.extend([Some(Vec::new()), Some(Vec::new()), Some(Vec::new())]);
        let (devices, pauses, end) = run(&listings);
        assert_eq!(devices, vec!["/dev/disk7"; PAUSES.len() + 1]);
        assert_eq!(pauses[..PAUSES.len()], PAUSES);
        assert_eq!(pauses[PAUSES.len()..], [CONFIRM_PAUSE; 3]);
        assert_eq!(end, Step::Gone);
    }

    #[test]
    fn gives_up_after_the_try_that_follows_the_last_pause() {
        let attached = Some(listed(TWO_IMAGES, APP));
        let (devices, pauses, end) = run(&vec![attached; PAUSES.len() + 2]);
        assert_eq!(devices, vec!["/dev/disk7"; PAUSES.len() + 1]);
        assert_eq!(pauses, [&PAUSES[..], &[CONFIRM_PAUSE]].concat());
        assert_eq!(end, Step::Stuck);
    }

    #[test]
    fn waits_for_an_image_still_attaching() {
        let attaching = Some(listed(ATTACHING, C));
        let (devices, pauses, end) = run(&vec![attaching; PAUSES.len() + 2]);
        assert_eq!(devices, Vec::<String>::new());
        assert_eq!(pauses, [&PAUSES[..], &[CONFIRM_PAUSE]].concat());
        assert_eq!(end, Step::Stuck);
    }

    #[test]
    fn a_failed_listing_does_not_count_as_gone() {
        let (devices, pauses, end) = run(&[
            None,
            None,
            None,
            Some(Vec::new()),
            Some(Vec::new()),
            Some(Vec::new()),
        ]);
        assert_eq!(devices, Vec::<String>::new());
        assert_eq!(
            pauses,
            [
                PAUSES[0],
                PAUSES[1],
                PAUSES[2],
                CONFIRM_PAUSE,
                CONFIRM_PAUSE
            ]
        );
        assert_eq!(end, Step::Gone);
    }
}

use crate::{
    config::Config,
    mountpoints,
    space::{Space, SpaceReader},
};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
};
use tokio::sync::OnceCell;
use udisks2::zbus::{
    self,
    fdo::ManagedObjects,
    names::OwnedInterfaceName,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

// The udisks2 crate drops the text that udisks sends with an error.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub cause: udisks2::Error,
    pub text: Option<String>,
    pub unlock_failed: bool,
}

impl Error {
    fn of_unlock(error: zbus::Error) -> Self {
        let error = Self::from(error);
        let is_authorized = !matches!(
            error.cause,
            udisks2::Error::NotAuthorized
                | udisks2::Error::NotAuthorizedCanObtain
                | udisks2::Error::NotAuthorizedDismissed
        );
        Self {
            unlock_failed: is_authorized,
            ..error
        }
    }
}

impl From<udisks2::Error> for Error {
    fn from(cause: udisks2::Error) -> Self {
        Self {
            cause,
            text: None,
            unlock_failed: false,
        }
    }
}

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        let text = match &error {
            zbus::Error::MethodError(_, text, _) => text.as_deref().unwrap_or_default(),
            _ => "",
        };
        let text = text.trim().lines().collect::<Vec<_>>().join(" ");
        Self {
            text: Some(text).filter(|text| !text.is_empty()),
            cause: error.into(),
            unlock_failed: false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.text {
            Some(text) => formatter.write_str(text),
            None => self.cause.fmt(formatter),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum Encryption {
    #[default]
    Unencrypted,
    Locked,
    Unlocked(Cleartext),
}

#[derive(Debug, Clone)]
pub struct Cleartext {
    pub object_path: String,
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Filesystem {
    #[default]
    Missing,
    NotMounted,
    Mounted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub used: String,
    pub free: String,
    pub percent: String,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default)]
pub struct Block {
    pub object_path: String,
    pub drive_path: String,
    pub dev: String,
    pub label: String,
    pub mount: Option<String>,
    pub fstype: String,
    pub mounted: bool,
    pub size: String,
    pub usage: Option<Usage>,
    pub encryption: Encryption,
    pub filesystem: Filesystem,
    pub is_partitioned: bool,
    pub partition_table: Option<String>,
    pub holds_root: bool,
    pub ignored: bool,
}

impl Block {
    pub fn is_partition_of(&self, disk: &Block) -> bool {
        self.partition_table.as_ref() == Some(&disk.object_path)
    }

    pub fn can_mount(&self) -> bool {
        matches!(self.encryption, Encryption::Locked) || self.filesystem == Filesystem::NotMounted
    }

    pub fn can_unmount(&self) -> bool {
        matches!(self.encryption, Encryption::Unlocked(_)) || self.filesystem == Filesystem::Mounted
    }

    fn has_device(&self, dev: &str) -> bool {
        self.dev == dev
            || matches!(&self.encryption, Encryption::Unlocked(cleartext)
                if cleartext.devices.iter().any(|name| name == dev))
    }

    fn filesystem_path(&self) -> String {
        match &self.encryption {
            Encryption::Unlocked(cleartext) => cleartext.object_path.clone(),
            Encryption::Unencrypted | Encryption::Locked => self.object_path.clone(),
        }
    }

    fn mounted_path(&self) -> Option<&String> {
        // A statvfs call on an autofs path starts the automount.
        self.mount
            .as_ref()
            .filter(|_| self.mounted && self.fstype != "autofs")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Removal {
    PowerOff,
    Eject,
}

#[derive(Debug, Clone)]
pub struct Drive {
    pub object_path: String,
    pub model: String,
    pub removal: Option<Removal>,
    pub removable: bool,
    pub blocks: Vec<Block>,
}

fn device_name(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| c != &'\0')
        .collect()
}

const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const ENCRYPTED: &str = "org.freedesktop.UDisks2.Encrypted";
const LOOP: &str = "org.freedesktop.UDisks2.Loop";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const PARTITION: &str = "org.freedesktop.UDisks2.Partition";
const PARTITION_TABLE: &str = "org.freedesktop.UDisks2.PartitionTable";

type Interfaces = HashMap<OwnedInterfaceName, HashMap<String, OwnedValue>>;

static CLIENT: OnceCell<udisks2::Client> = OnceCell::const_new();

async fn shared_client() -> udisks2::Result<&'static udisks2::Client> {
    CLIENT.get_or_try_init(udisks2::Client::new).await
}

fn property<T: TryFrom<OwnedValue>>(
    interfaces: &Interfaces,
    interface: &str,
    name: &str,
) -> Option<T> {
    let value = interfaces.get(interface)?.get(name)?.try_clone().ok()?;
    T::try_from(value).ok()
}

fn encryption_of(objects: &ManagedObjects, interfaces: &Interfaces) -> Option<Encryption> {
    if !interfaces.contains_key(ENCRYPTED) {
        return Some(Encryption::Unencrypted);
    }
    let cleartext_path: OwnedObjectPath = property(interfaces, ENCRYPTED, "CleartextDevice")?;
    if cleartext_path.as_str() == "/" {
        return Some(Encryption::Locked);
    }
    let cleartext = objects.get(&cleartext_path)?;
    Some(Encryption::Unlocked(Cleartext {
        object_path: cleartext_path.to_string(),
        devices: vec![
            device_name(&property::<Vec<u8>>(cleartext, BLOCK, "Device")?),
            device_name(&property::<Vec<u8>>(cleartext, BLOCK, "PreferredDevice")?),
        ],
    }))
}

fn cleartext_of<'a>(
    objects: &'a ManagedObjects,
    interfaces: &Interfaces,
) -> Option<&'a Interfaces> {
    let path: OwnedObjectPath = property(interfaces, ENCRYPTED, "CleartextDevice")?;
    objects.get(&path)
}

fn filesystem_of(objects: &ManagedObjects, interfaces: &Interfaces) -> Filesystem {
    let cleartext = cleartext_of(objects, interfaces);
    match mount_points_of(cleartext.unwrap_or(interfaces)) {
        None => Filesystem::Missing,
        Some(mount_points) if mount_points.is_empty() => Filesystem::NotMounted,
        Some(_) => Filesystem::Mounted,
    }
}

fn mount_points_of(interfaces: &Interfaces) -> Option<Vec<String>> {
    let mount_points: Vec<Vec<u8>> = property(interfaces, FILESYSTEM, "MountPoints")?;
    Some(mount_points.iter().map(|path| device_name(path)).collect())
}

fn is_ignored(objects: &ManagedObjects, interfaces: &Interfaces, config: &Config) -> bool {
    let cleartext = cleartext_of(objects, interfaces);
    let has_ignored_type = [Some(interfaces), cleartext]
        .into_iter()
        .flatten()
        .filter_map(|device| property::<String>(device, BLOCK, "IdType"))
        .any(|fstype| config.ignores_fstype(&fstype));
    let mount_points = mount_points_of(cleartext.unwrap_or(interfaces)).unwrap_or_default();
    let has_only_ignored_paths =
        !mount_points.is_empty() && mount_points.iter().all(|path| config.ignores_path(path));
    has_ignored_type || has_only_ignored_paths
}

fn removal_of(interfaces: &Interfaces) -> Option<Removal> {
    let supports = |name| property(interfaces, DRIVE, name).unwrap_or(false);
    if supports("CanPowerOff") {
        Some(Removal::PowerOff)
    } else if supports("Ejectable") {
        Some(Removal::Eject)
    } else {
        None
    }
}

fn drive_from(path: &OwnedObjectPath, interfaces: &Interfaces) -> Option<Drive> {
    Some(Drive {
        object_path: path.to_string(),
        model: property(interfaces, DRIVE, "Model")?,
        removal: removal_of(interfaces),
        removable: property(interfaces, DRIVE, "Removable").unwrap_or(false),
        blocks: Vec::new(),
    })
}

fn is_free_loop(interfaces: &Interfaces) -> bool {
    property::<Vec<u8>>(interfaces, LOOP, "BackingFile")
        .is_some_and(|backing_file| matches!(backing_file.as_slice(), [] | [0]))
}

fn block_from(
    objects: &ManagedObjects,
    path: &OwnedObjectPath,
    interfaces: &Interfaces,
    config: &Config,
    size_text: impl Fn(u64) -> String,
) -> Option<Block> {
    let crypto_backing_device: OwnedObjectPath =
        property(interfaces, BLOCK, "CryptoBackingDevice")?;
    if crypto_backing_device.as_str() != "/" {
        return None;
    }
    if is_free_loop(interfaces) {
        return None;
    }
    let encryption = encryption_of(objects, interfaces)?;
    let filesystem = filesystem_of(objects, interfaces);
    // The ISO image of an installer has a filesystem and a partition table on the same device.
    let is_partitioned =
        interfaces.contains_key(PARTITION_TABLE) && filesystem == Filesystem::Missing;
    Some(Block {
        object_path: path.to_string(),
        drive_path: property::<OwnedObjectPath>(interfaces, BLOCK, "Drive")?.to_string(),
        dev: device_name(&property::<Vec<u8>>(interfaces, BLOCK, "Device")?),
        label: property(interfaces, BLOCK, "IdLabel")?,
        mount: None,
        fstype: property(interfaces, BLOCK, "IdType")?,
        mounted: false,
        size: property(interfaces, BLOCK, "Size")
            .map(size_text)
            .unwrap_or_default(),
        usage: None,
        encryption,
        filesystem,
        is_partitioned,
        partition_table: property::<OwnedObjectPath>(interfaces, PARTITION, "Table")
            .map(|table| table.to_string()),
        holds_root: false,
        ignored: is_ignored(objects, interfaces, config),
    })
}

fn devices_below_root(objects: &ManagedObjects, sysfs: &Path) -> HashSet<String> {
    objects
        .values()
        .filter(|interfaces| {
            mount_points_of(interfaces).is_some_and(|paths| paths.iter().any(|path| path == "/"))
        })
        .filter_map(|interfaces| property::<Vec<u8>>(interfaces, BLOCK, "Device"))
        .flat_map(|dev| with_devices_below(&device_name(&dev), sysfs))
        .collect()
}

fn with_devices_below(dev: &str, sysfs: &Path) -> Vec<String> {
    let slaves = sysfs.join(dev.trim_start_matches("/dev/")).join("slaves");
    let mut devices = vec![dev.to_owned()];
    for slave in std::fs::read_dir(slaves).into_iter().flatten().flatten() {
        let slave_dev = format!("/dev/{}", slave.file_name().to_string_lossy());
        devices.extend(with_devices_below(&slave_dev, sysfs));
    }
    devices
}

fn drives_from_objects(
    objects: &ManagedObjects,
    config: &Config,
    size_text: impl Fn(u64) -> String,
) -> Vec<Drive> {
    let mut drives: Vec<Drive> = objects
        .iter()
        .filter_map(|(path, interfaces)| drive_from(path, interfaces))
        .collect();

    for (path, interfaces) in objects {
        let Some(block) = block_from(objects, path, interfaces, config, &size_text) else {
            continue;
        };
        if let Some(drive) = drives
            .iter_mut()
            .find(|d| d.object_path == block.drive_path)
        {
            drive.blocks.push(block);
        } else {
            drives.push(Drive {
                object_path: block.drive_path.clone(),
                model: String::new(),
                removal: None,
                removable: false,
                blocks: vec![block],
            });
        }
    }

    drives
}

pub async fn collect_drives_from_udisk(config: &Config) -> udisks2::Result<Vec<Drive>> {
    let client = shared_client().await?;
    let objects = client
        .object_manager()
        .get_managed_objects()
        .await
        .unwrap_or_default();
    let mut drives = drives_from_objects(&objects, config, |size| size_for_display(client, size));
    let root_devices = devices_below_root(&objects, Path::new("/sys/class/block"));
    for block in drives.iter_mut().flat_map(|drive| &mut drive.blocks) {
        block.holds_root = root_devices.contains(&block.dev);
    }
    Ok(drives)
}

fn size_for_display(client: &udisks2::Client, size: u64) -> String {
    client.size_for_display(size, true, false)
}

pub async fn collect_all(
    config: &Config,
    space_reader: &mut SpaceReader,
) -> udisks2::Result<Vec<Drive>> {
    let client = shared_client().await?;
    let drives = collect_drives_from_udisk(config).await?;
    let mounts = mountpoints::MountPoint::collect(config);
    let mut drives = merge_mounts(drives, mounts);
    let spaces = space_reader.read(mounted_paths(&drives)).await;
    add_usage(&mut drives, &spaces, |size| size_for_display(client, size));
    Ok(drives)
}

fn merge_mounts(mut drives: Vec<Drive>, mounts: Vec<mountpoints::MountPoint>) -> Vec<Drive> {
    let mut fstab = Drive {
        object_path: "fstab".to_owned(),
        model: String::new(),
        removal: None,
        removable: false,
        blocks: Vec::new(),
    };

    for i in mounts {
        let block = drives
            .iter_mut()
            .find(|d| d.blocks.iter().any(|b| b.has_device(&i.dev)))
            .and_then(|d| d.blocks.iter_mut().find(|b| b.has_device(&i.dev)));
        if let Some(block) = block {
            // The first line is the first mount, and the fstab lines that are not mounted come last.
            if block.mount.is_none() {
                block.mount = i.path;
                block.mounted = i.mounted;
            }
        } else {
            fstab.blocks.push(Block {
                object_path: String::new(),
                drive_path: fstab.object_path.clone(),
                dev: i.dev,
                label: String::new(),
                mount: i.path,
                fstype: i.fs,
                mounted: i.mounted,
                size: String::new(),
                usage: None,
                ..Block::default()
            });
        }
    }

    drives.push(fstab);
    drives.sort_by_cached_key(|b| (!b.removable, b.object_path.clone()));
    for i in &mut drives {
        i.blocks.sort_by_cached_key(|b| b.dev.clone());
    }

    drives
}

fn mounted_paths(drives: &[Drive]) -> HashSet<String> {
    drives
        .iter()
        .flat_map(|drive| &drive.blocks)
        .filter_map(Block::mounted_path)
        .cloned()
        .collect()
}

fn add_usage(
    drives: &mut [Drive],
    spaces: &HashMap<String, Space>,
    size_text: impl Fn(u64) -> String,
) {
    for block in drives.iter_mut().flat_map(|drive| &mut drive.blocks) {
        let Some(space) = block.mounted_path().and_then(|path| spaces.get(path)) else {
            continue;
        };
        if block.size.is_empty() {
            block.size = size_text(space.total);
        }
        block.usage = Some(Usage {
            used: size_text(space.used),
            free: size_text(space.free),
            percent: format!("{}%", space.used_percent),
        });
    }
}

async fn object(path: &str) -> udisks2::Result<udisks2::Object> {
    Ok(shared_client().await?.object(path)?)
}

fn no_options() -> HashMap<&'static str, Value<'static>> {
    HashMap::new()
}

async fn mount_filesystem(object_path: &str) -> Result<String, Error> {
    let filesystem = object(object_path).await?.filesystem().await?;
    Ok(filesystem.inner().call("Mount", &(no_options(),)).await?)
}

async fn unmount_filesystem(object_path: &str) -> Result<(), Error> {
    let filesystem = object(object_path).await?.filesystem().await?;
    Ok(filesystem.inner().call("Unmount", &(no_options(),)).await?)
}

pub async fn mount(block: &Block) -> Result<String, Error> {
    mount_filesystem(&block.filesystem_path()).await
}

pub async fn unlock_and_mount(block: &Block, passphrase: &str) -> Result<String, Error> {
    let encrypted = object(&block.object_path).await?.encrypted().await?;
    let cleartext_path: OwnedObjectPath = encrypted
        .inner()
        .call("Unlock", &(passphrase, no_options()))
        .await
        .map_err(Error::of_unlock)?;
    mount_filesystem(&cleartext_path).await
}

pub async fn unmount(block: &Block) -> Result<(), Error> {
    let Encryption::Unlocked(cleartext) = &block.encryption else {
        return unmount_filesystem(&block.object_path).await;
    };
    if let Ok(filesystem) = object(&cleartext.object_path).await?.filesystem().await {
        if !filesystem.mount_points().await?.is_empty() {
            unmount_filesystem(&cleartext.object_path).await?;
        }
    }
    let encrypted = object(&block.object_path).await?.encrypted().await?;
    Ok(encrypted.inner().call("Lock", &(no_options(),)).await?)
}

pub async fn unmount_everywhere(block: &Block) -> Result<(), Error> {
    let path = block.filesystem_path();

    // One udisks call removes only one mount point.
    if let Ok(filesystem) = object(&path).await?.filesystem().await {
        for _ in filesystem.mount_points().await?.iter().skip(1) {
            unmount_filesystem(&path).await?;
        }
    }
    unmount(block).await
}

pub async fn mount_points(block: &Block) -> udisks2::Result<Vec<String>> {
    let client = shared_client().await?;

    let mount_points = client
        .object(block.filesystem_path())?
        .filesystem()
        .await?
        .mount_points()
        .await?;

    Ok(mount_points.iter().map(|path| device_name(path)).collect())
}

pub async fn remove_drive(drive_path: &str, removal: Removal) -> Result<(), Error> {
    let drive = object(drive_path).await?.drive().await?;
    let method = match removal {
        Removal::PowerOff => "PowerOff",
        Removal::Eject => "Eject",
    };
    Ok(drive.inner().call(method, &(no_options(),)).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use udisks2::zbus::{
        message::Message,
        names::{InterfaceName, OwnedErrorName},
    };

    fn method_error(name: &str, text: Option<&str>) -> zbus::Error {
        let name = OwnedErrorName::try_from(format!("org.freedesktop.UDisks2.Error.{name}"));
        let message = Message::method("/", "Mount").unwrap().build(&()).unwrap();
        zbus::Error::MethodError(name.unwrap(), text.map(str::to_owned), message)
    }

    // The prompt opens again after a failed unlock. The text cannot tell this, because it can change
    // between udisks versions. Without authorization, a new passphrase does not help the user.
    #[test]
    fn unlock_failed_except_without_authorization() {
        for (name, expected) in [
            ("Failed", true),
            ("TimedOut", true),
            ("NotAuthorized", false),
            ("NotAuthorizedCanObtain", false),
            ("NotAuthorizedDismissed", false),
        ] {
            let error = Error::of_unlock(method_error(name, Some("text")));
            assert_eq!(error.unlock_failed, expected, "{name}");
            assert_eq!(error.to_string(), "text");
        }
        assert!(!Error::from(method_error("Failed", None)).unlock_failed);
    }

    // A wrong passphrase and a damaged filesystem have the same error name, `Failed`.
    // Only the text tells the user what to do. The name must stay, because it tells that a device is busy.
    #[test]
    fn error_keeps_the_text_of_udisks() {
        let error = |name: &str, text: Option<&str>| Error::from(method_error(name, text));
        let failed = udisks2::Error::Failed.to_string();
        let cases = [
            (Some("Incorrect passphrase."), "Incorrect passphrase."),
            (
                Some("exit status 1:\nstderr: bad disk\n"),
                "exit status 1: stderr: bad disk",
            ),
            (Some(" \n"), &failed),
            (None, &failed),
        ];
        for (text, expected) in cases {
            let error = error("Failed", text);
            assert_eq!(error.to_string(), expected);
            assert_eq!(error.cause, udisks2::Error::Failed);
        }
        let busy = error("DeviceBusy", Some("target is busy"));
        assert_eq!(busy.cause, udisks2::Error::DeviceBusy);
    }

    fn luks_block(encryption: Encryption) -> Block {
        Block {
            object_path: "/org/freedesktop/UDisks2/block_devices/sdc2".to_owned(),
            drive_path: "/org/freedesktop/UDisks2/drives/disk".to_owned(),
            dev: "/dev/sdc2".to_owned(),
            label: String::new(),
            mount: None,
            fstype: "crypto_LUKS".to_owned(),
            mounted: false,
            size: String::new(),
            usage: None,
            encryption,
            ..Block::default()
        }
    }

    fn unlocked() -> Encryption {
        Encryption::Unlocked(Cleartext {
            object_path: "/org/freedesktop/UDisks2/block_devices/dm_2d0".to_owned(),
            devices: vec!["/dev/dm-0".to_owned(), "/dev/mapper/luks-1234".to_owned()],
        })
    }

    // An unlocked LUKS partition shows as one row. /proc/self/mounts names its
    // filesystem /dev/mapper/<name> (mount tools) or /dev/dm-N, never the LUKS
    // partition, so the row must match both names to show its mount point.
    #[test]
    fn unlocked_row_matches_cleartext_device_names() {
        let block = luks_block(unlocked());
        assert!(block.has_device("/dev/mapper/luks-1234"));
        assert!(block.has_device("/dev/dm-0"));
        assert!(block.has_device("/dev/sdc2"));
        assert!(!block.has_device("/dev/mapper/other"));
    }

    // A locked row must not take the mount of a cleartext device: the row of
    // a locked partition never shows a mount.
    #[test]
    fn locked_row_matches_only_its_own_device() {
        let block = luks_block(Encryption::Locked);
        assert!(block.has_device("/dev/sdc2"));
        assert!(!block.has_device("/dev/mapper/luks-1234"));
    }

    fn drive_with_block(dev: &str) -> Drive {
        Drive {
            object_path: "/org/freedesktop/UDisks2/drives/disk".to_owned(),
            model: String::new(),
            removal: None,
            removable: false,
            blocks: vec![Block {
                dev: dev.to_owned(),
                fstype: "btrfs".to_owned(),
                ..luks_block(Encryption::Unencrypted)
            }],
        }
    }

    fn mount_line(dev: &str, path: &str, mounted: bool) -> mountpoints::MountPoint {
        mountpoints::MountPoint {
            dev: dev.to_owned(),
            path: Some(path.to_owned()),
            fs: "btrfs".to_owned(),
            mounted,
        }
    }

    fn block_of<'a>(drives: &'a [Drive], dev: &str) -> &'a Block {
        drives
            .iter()
            .flat_map(|drive| &drive.blocks)
            .find(|block| block.dev == dev)
            .unwrap()
    }

    // A btrfs partition is often mounted many times, one subvolume at each path.
    // The row must show the first mount (the root subvolume at / on a usual system), not the last one,
    // which can be any subvolume (on the test system /var/cache/pacman/pkg). `l` goes to this path.
    #[test]
    fn device_with_many_mounts_shows_first_mount() {
        let mounts = vec![
            mount_line("/dev/sda2", "/", true),
            mount_line("/dev/sda2", "/home", true),
            mount_line("/dev/sda2", "/var/cache/pacman/pkg", true),
        ];
        let drives = merge_mounts(vec![drive_with_block("/dev/sda2")], mounts);
        assert_eq!(block_of(&drives, "/dev/sda2").mount.as_deref(), Some("/"));
    }

    // MountPoint::collect lists the fstab lines that are not mounted after the mounted lines.
    // Such a line must not hide a real mount of the same device, else the row shows O for a mounted device.
    #[test]
    fn fstab_line_does_not_hide_real_mount() {
        let mounts = vec![
            mount_line("/dev/sdb1", "/run/media/user/data", true),
            mount_line("/dev/sdb1", "/mnt/data", false),
        ];
        let drives = merge_mounts(vec![drive_with_block("/dev/sdb1")], mounts);
        let block = block_of(&drives, "/dev/sdb1");
        assert_eq!(block.mount.as_deref(), Some("/run/media/user/data"));
        assert!(block.mounted);
    }

    // statvfs on the path of an automount that is not used yet starts its mount, for example a connection to a NAS.
    // An fstab path where nothing is mounted belongs to the filesystem of its parent directory.
    #[test]
    fn space_is_read_only_from_real_mounts() {
        let automount = mountpoints::MountPoint {
            fs: "autofs".to_owned(),
            ..mount_line("systemd-1", "/mnt/nas", true)
        };
        let mounts = vec![
            mount_line("/dev/sda2", "/", true),
            automount,
            mount_line("mega:", "/mnt/mega", true),
            mount_line("/dev/sdb1", "/mnt/backup", false),
        ];
        let drives = merge_mounts(vec![drive_with_block("/dev/sda2")], mounts);
        assert_eq!(
            mounted_paths(&drives),
            HashSet::from(["/".to_owned(), "/mnt/mega".to_owned()])
        );
    }

    // udisks does not know network and FUSE mounts, so only the filesystem tells their size.
    // A device that udisks knows keeps the size of the device, which is larger than its filesystem.
    #[test]
    fn usage_goes_to_the_row_of_its_mount() {
        let mounts = vec![
            mount_line("/dev/sda2", "/", true),
            mount_line("mega:", "/mnt/mega", true),
            mount_line("dead-server:", "/mnt/dead", true),
        ];
        let mut disk = drive_with_block("/dev/sda2");
        disk.blocks[0].size = "device size".to_owned();
        let mut drives = merge_mounts(vec![disk], mounts);
        let space = |total, used, free, used_percent| Space {
            total,
            used,
            free,
            used_percent,
        };
        let spaces = HashMap::from([
            ("/".to_owned(), space(100, 74, 22, 78)),
            ("/mnt/mega".to_owned(), space(20, 8, 12, 40)),
        ]);
        add_usage(&mut drives, &spaces, |size| format!("{size} B"));

        let disk = block_of(&drives, "/dev/sda2");
        assert_eq!(disk.size, "device size");
        assert_eq!(
            disk.usage,
            Some(Usage {
                used: "74 B".to_owned(),
                free: "22 B".to_owned(),
                percent: "78%".to_owned(),
            })
        );
        let mega = block_of(&drives, "mega:");
        assert_eq!(mega.size, "20 B");
        assert_eq!(mega.usage.as_ref().unwrap().percent, "40%");
        let dead = block_of(&drives, "dead-server:");
        assert_eq!(dead.size, "");
        assert_eq!(dead.usage, None);
    }

    const DISK: &str = "/org/freedesktop/UDisks2/drives/disk";
    const DISK_BLOCK: &str = "/org/freedesktop/UDisks2/block_devices/sdc";
    const PARTITION: &str = "/org/freedesktop/UDisks2/block_devices/sdc2";
    const CLEARTEXT: &str = "/org/freedesktop/UDisks2/block_devices/dm_2d0";
    const LOOP0: &str = "/org/freedesktop/UDisks2/block_devices/loop0";
    const LOOP1: &str = "/org/freedesktop/UDisks2/block_devices/loop1";

    fn value(value: impl Into<Value<'static>>) -> OwnedValue {
        value.into().try_into().unwrap()
    }

    fn path_value(path: &str) -> OwnedValue {
        value(OwnedObjectPath::try_from(path).unwrap())
    }

    fn device_value(dev: &str) -> OwnedValue {
        value(format!("{dev}\0").into_bytes())
    }

    fn interfaces<const N: usize>(name: &str, properties: [(&str, OwnedValue); N]) -> Interfaces {
        let properties = properties
            .into_iter()
            .map(|(property, value)| (property.to_owned(), value))
            .collect();
        HashMap::from([(InterfaceName::try_from(name).unwrap().into(), properties)])
    }

    fn drive_object(model: &str) -> Interfaces {
        interfaces(DRIVE, [("Model", value(model.to_owned()))])
    }

    fn block_object(dev: &str, drive: &str) -> Interfaces {
        interfaces(
            BLOCK,
            [
                ("Device", device_value(dev)),
                ("PreferredDevice", device_value(dev)),
                ("Drive", path_value(drive)),
                ("CryptoBackingDevice", path_value("/")),
                ("IdLabel", value("data")),
                ("IdType", value("ext4")),
                ("Size", value(1024_u64)),
            ],
        )
    }

    fn encrypted(mut object: Interfaces, cleartext_device: &str) -> Interfaces {
        object.extend(interfaces(
            ENCRYPTED,
            [("CleartextDevice", path_value(cleartext_device))],
        ));
        object
    }

    fn cleartext_object(crypto_backing_device: &str) -> Interfaces {
        let mut object = block_object("/dev/dm-0", "/");
        let block = object.get_mut(BLOCK).unwrap();
        block.insert(
            "PreferredDevice".to_owned(),
            device_value("/dev/mapper/luks-1234"),
        );
        block.insert(
            "CryptoBackingDevice".to_owned(),
            path_value(crypto_backing_device),
        );
        object
    }

    fn loop_object(dev: &str, backing_file: &str) -> Interfaces {
        let mut object = block_object(dev, "/");
        object.extend(interfaces(
            LOOP,
            [("BackingFile", device_value(backing_file))],
        ));
        object
    }

    fn with_filesystem(mut object: Interfaces, mount_points: &[&str]) -> Interfaces {
        let mount_points: Vec<Vec<u8>> = mount_points
            .iter()
            .map(|path| format!("{path}\0").into_bytes())
            .collect();
        object.extend(interfaces(
            FILESYSTEM,
            [("MountPoints", value(mount_points))],
        ));
        object
    }

    fn partition_object(dev: &str) -> Interfaces {
        let mut object = block_object(dev, DISK);
        object.extend(interfaces(
            super::PARTITION,
            [("Table", path_value(DISK_BLOCK))],
        ));
        object
    }

    fn partitioned(mut object: Interfaces) -> Interfaces {
        object.extend(interfaces(PARTITION_TABLE, [("Type", value("gpt"))]));
        object
    }

    fn managed(objects: Vec<(&str, Interfaces)>) -> ManagedObjects {
        objects
            .into_iter()
            .map(|(path, interfaces)| (OwnedObjectPath::try_from(path).unwrap(), interfaces))
            .collect()
    }

    fn scan(objects: Vec<(&str, Interfaces)>) -> Vec<Drive> {
        scan_with_config(objects, &Config::default())
    }

    fn scan_with_config(objects: Vec<(&str, Interfaces)>, config: &Config) -> Vec<Drive> {
        drives_from_objects(&managed(objects), config, |size| format!("{size} B"))
    }

    fn with_type(mut object: Interfaces, fstype: &str) -> Interfaces {
        let block = object.get_mut(BLOCK).unwrap();
        block.insert("IdType".to_owned(), value(fstype.to_owned()));
        object
    }

    // The scan builds all rows from one GetManagedObjects reply. Each column must come
    // from its own udisks property, and udisks ends the Device bytes with a NUL.
    // The model is a property of the drive object, not of the partition.
    #[test]
    fn scan_shows_partition_on_its_drive() {
        let drives = scan(vec![
            (DISK, drive_object("SanDisk 3.2Gen1")),
            (PARTITION, block_object("/dev/sdc2", DISK)),
        ]);
        let [drive] = drives.as_slice() else {
            panic!("expected one drive: {drives:?}")
        };
        assert_eq!(drive.object_path, DISK);
        assert_eq!(drive.model, "SanDisk 3.2Gen1");
        let [block] = drive.blocks.as_slice() else {
            panic!("expected one row: {drive:?}")
        };
        assert_eq!(block.object_path, PARTITION);
        assert_eq!(block.drive_path, DISK);
        assert_eq!(block.dev, "/dev/sdc2");
        assert_eq!(block.label, "data");
        assert_eq!(block.fstype, "ext4");
        assert_eq!(block.size, "1024 B");
        assert!(matches!(block.encryption, Encryption::Unencrypted));
    }

    // Only PowerOff makes a USB drive safe to pull, so it goes first. A card reader or a CD drive can
    // support only Eject. An internal disk supports nothing, and `e` must know this before it unmounts.
    #[test]
    fn scan_tells_how_a_drive_can_be_removed() {
        let cases = [
            ((true, true), Some(Removal::PowerOff)),
            ((true, false), Some(Removal::PowerOff)),
            ((false, true), Some(Removal::Eject)),
            ((false, false), None),
        ];
        for ((can_power_off, ejectable), expected) in cases {
            let properties = [
                ("Model", value("SanDisk 3.2Gen1")),
                ("CanPowerOff", value(can_power_off)),
                ("Ejectable", value(ejectable)),
            ];
            let drives = scan(vec![(DISK, interfaces(DRIVE, properties))]);
            assert_eq!(drives[0].removal, expected);
        }
        assert_eq!(scan(vec![(DISK, drive_object("old"))])[0].removal, None);
    }

    // The user opens mmtui for the stick, and the cursor starts on the first row.
    // The partitions must stay with their disk, and a drive without the property is an internal disk.
    #[test]
    fn removable_drives_come_first() {
        let drive_object = |removable: Option<bool>| {
            let mut object = drive_object("disk");
            let properties = object.get_mut(DRIVE).unwrap();
            properties.extend(removable.map(|hint| ("Removable".to_owned(), value(hint))));
            object
        };
        let drives = scan(vec![
            ("/drives/a", drive_object(Some(false))),
            ("/drives/b", drive_object(None)),
            ("/drives/c", drive_object(Some(true))),
            ("/drives/d", drive_object(Some(true))),
            ("/blocks/a", block_object("/dev/nvme0n1", "/drives/a")),
            ("/blocks/b", block_object("/dev/sda", "/drives/b")),
            ("/blocks/c", block_object("/dev/sdc", "/drives/c")),
            ("/blocks/c1", block_object("/dev/sdc1", "/drives/c")),
            ("/blocks/d", block_object("/dev/sdb", "/drives/d")),
            (LOOP0, block_object("/dev/loop0", "/")),
        ]);
        let drives = merge_mounts(drives, vec![mount_line("mega:", "/mnt/mega", true)]);
        let rows: Vec<&str> = drives
            .iter()
            .flat_map(|drive| &drive.blocks)
            .map(|block| block.dev.as_str())
            .collect();
        assert_eq!(
            rows,
            [
                "/dev/sdc",
                "/dev/sdc1",
                "/dev/sdb",
                "/dev/loop0",
                "/dev/nvme0n1",
                "/dev/sda",
                "mega:"
            ]
        );
    }

    // udisks shows the cleartext device of an unlocked LUKS partition as a second block.
    // It must not be a second row. The partition row needs the cleartext names,
    // else a mount of the cleartext device does not join the row.
    #[test]
    fn unlocked_partition_is_one_row_with_cleartext_names() {
        let drives = scan(vec![
            (
                PARTITION,
                encrypted(block_object("/dev/sdc2", DISK), CLEARTEXT),
            ),
            (CLEARTEXT, cleartext_object(PARTITION)),
        ]);
        let rows: Vec<&Block> = drives.iter().flat_map(|drive| &drive.blocks).collect();
        let [row] = rows.as_slice() else {
            panic!("expected one row: {rows:?}")
        };
        assert_eq!(row.dev, "/dev/sdc2");
        let Encryption::Unlocked(cleartext) = &row.encryption else {
            panic!("expected an unlocked row: {row:?}")
        };
        assert_eq!(cleartext.object_path, CLEARTEXT);
        assert_eq!(cleartext.devices, ["/dev/dm-0", "/dev/mapper/luks-1234"]);
    }

    // `m` asks for the passphrase only on a locked row.
    // Without it, mmtui tries to mount the LUKS container and fails.
    #[test]
    fn luks_partition_without_cleartext_device_is_locked() {
        let drives = scan(vec![(
            PARTITION,
            encrypted(block_object("/dev/sdc2", DISK), "/"),
        )]);
        assert!(matches!(drives[0].blocks[0].encryption, Encryption::Locked));
    }

    // Loop devices have no udisks drive (Drive is "/"). They must still show as rows.
    #[test]
    fn block_without_drive_shows_as_row() {
        let drives = scan(vec![(LOOP0, block_object("/dev/loop0", "/"))]);
        let [drive] = drives.as_slice() else {
            panic!("expected one drive: {drives:?}")
        };
        assert_eq!(drive.object_path, "/");
        assert_eq!(drive.blocks[0].dev, "/dev/loop0");
    }

    // udisks lists a loop device also when it has no backing file. This free device has size 0
    // and nothing to mount, so its row is only noise. A loop device with a file must still show.
    #[test]
    fn free_loop_device_is_not_a_row() {
        let drives = scan(vec![
            (LOOP0, loop_object("/dev/loop0", "")),
            (LOOP1, loop_object("/dev/loop1", "/home/user/disk.img")),
        ]);
        let rows: Vec<&str> = drives
            .iter()
            .flat_map(|drive| &drive.blocks)
            .map(|block| block.dev.as_str())
            .collect();
        assert_eq!(rows, ["/dev/loop1"]);
    }

    // `m` and `u` on a disk go to its partitions, and only udisks knows which ones it can mount.
    // A swap, LVM or extended partition has no filesystem, and an attempt to mount it is a false error.
    // The filesystem of an open LUKS partition is on its cleartext device.
    #[test]
    fn scan_tells_which_partitions_can_be_mounted_or_unmounted() {
        let luks = |cleartext| encrypted(partition_object("/dev/sdc2"), cleartext);
        let cases = [
            ("swap", partition_object("/dev/sdc2"), None, (false, false)),
            (
                "filesystem that is not mounted",
                with_filesystem(partition_object("/dev/sdc2"), &[]),
                None,
                (true, false),
            ),
            (
                "mounted filesystem",
                with_filesystem(partition_object("/dev/sdc2"), &["/mnt/data"]),
                None,
                (false, true),
            ),
            ("locked", luks("/"), None, (true, false)),
            (
                "open, not mounted",
                luks(CLEARTEXT),
                Some(with_filesystem(cleartext_object(PARTITION), &[])),
                (true, true),
            ),
            (
                "open and mounted",
                luks(CLEARTEXT),
                Some(with_filesystem(cleartext_object(PARTITION), &["/mnt/data"])),
                (false, true),
            ),
            (
                "open, with LVM",
                luks(CLEARTEXT),
                Some(cleartext_object(PARTITION)),
                (false, true),
            ),
        ];
        for (name, partition, cleartext, expected) in cases {
            let mut objects = vec![(PARTITION, partition)];
            objects.extend(cleartext.map(|object| (CLEARTEXT, object)));
            let drives = scan(objects);
            let block = block_of(&drives, "/dev/sdc2");
            assert_eq!((block.can_mount(), block.can_unmount()), expected, "{name}");
        }
    }

    // The user ignores a type because its devices are only noise, for example the swap on zram.
    // Such a device is never in /proc/self/mounts, so a filter of the mounts does not remove it.
    // The user knows an open LUKS partition by the filesystem in it.
    #[test]
    fn device_with_ignored_type_is_ignored_also_when_it_is_not_mounted() {
        let config = Config {
            fstype_ignore: vec!["swap".to_owned()],
            path_ignore: Vec::new(),
        };
        let partition = |fstype| with_type(partition_object("/dev/sdc2"), fstype);
        let luks = || encrypted(partition("crypto_LUKS"), CLEARTEXT);
        let cleartext = |fstype| Some(with_type(cleartext_object(PARTITION), fstype));
        let cases = [
            ("swap", partition("swap"), None, true),
            ("other type", partition("ext4"), None, false),
            ("swap in LUKS", luks(), cleartext("swap"), true),
            ("other type in LUKS", luks(), cleartext("ext4"), false),
        ];
        for (name, partition, cleartext, expected) in cases {
            let mut objects = vec![(PARTITION, partition)];
            objects.extend(cleartext.map(|object| (CLEARTEXT, object)));
            let drives = scan_with_config(objects, &config);
            assert_eq!(block_of(&drives, "/dev/sdc2").ignored, expected, "{name}");
        }
    }

    // A device below an ignored path showed as not mounted, which is false. A btrfs partition can have
    // one subvolume below an ignored path, and this must not hide the root filesystem.
    #[test]
    fn mounted_device_is_ignored_only_if_all_its_paths_are() {
        let config = Config {
            fstype_ignore: Vec::new(),
            path_ignore: vec!["/tmp".to_owned()],
        };
        let cases: [(&[&str], bool); 4] = [
            (&[], false),
            (&["/mnt/data"], false),
            (&["/tmp/usb", "/tmp/copy"], true),
            (&["/tmp/usb", "/mnt/data"], false),
        ];
        for (paths, expected) in cases {
            let partition = || partition_object("/dev/sdc2");
            let plain = vec![(PARTITION, with_filesystem(partition(), paths))];
            let luks = vec![
                (PARTITION, encrypted(partition(), CLEARTEXT)),
                (
                    CLEARTEXT,
                    with_filesystem(cleartext_object(PARTITION), paths),
                ),
            ];
            for objects in [plain, luks] {
                let drives = scan_with_config(objects, &config);
                let block = block_of(&drives, "/dev/sdc2");
                assert_eq!(block.ignored, expected, "{paths:?} {:?}", block.encryption);
            }
        }
    }

    // The names do not tell which disk a partition belongs to: /dev/nvme0n1p1 is on /dev/nvme0n1,
    // but /dev/loop10 is not on /dev/loop1. Only the udisks table path is reliable.
    #[test]
    fn scan_joins_partition_to_its_disk() {
        let drives = scan(vec![
            (DISK_BLOCK, partitioned(block_object("/dev/sdc", DISK))),
            (PARTITION, partition_object("/dev/sdc2")),
            (LOOP0, block_object("/dev/sdcc", DISK)),
        ]);
        let disk = block_of(&drives, "/dev/sdc");
        assert!(disk.is_partitioned);
        assert!(block_of(&drives, "/dev/sdc2").is_partition_of(disk));
        assert!(!block_of(&drives, "/dev/sdc2").is_partitioned);
        assert!(!block_of(&drives, "/dev/sdcc").is_partition_of(disk));
        assert!(!disk.is_partition_of(disk));
    }

    // The ISO image of a Linux installer has a filesystem on the disk and also a partition table.
    // `m` on such a stick mounts the disk itself, and it must not go to the partitions.
    #[test]
    fn disk_with_its_own_filesystem_is_not_partitioned() {
        let iso = with_filesystem(partitioned(block_object("/dev/sdc", DISK)), &[]);
        let drives = scan(vec![(DISK_BLOCK, iso)]);
        assert!(!drives[0].blocks[0].is_partitioned);
    }

    // `u` on the system disk must stop before it unmounts /boot. The root filesystem is often on
    // LVM in LUKS, where no partition has the mount point /, so the kernel must tell the partition.
    #[test]
    fn root_is_found_through_lvm_and_luks() {
        let sysfs = std::env::temp_dir().join(format!("mmtui-{}-sysfs", std::process::id()));
        for slave in ["dm-1/slaves/dm-0", "dm-0/slaves/sdc2", "sdc2", "dm-2"] {
            std::fs::create_dir_all(sysfs.join(slave)).unwrap();
        }
        let objects = managed(vec![
            (PARTITION, partition_object("/dev/sdc2")),
            (
                "/lvm/root",
                with_filesystem(block_object("/dev/dm-1", "/"), &["/home", "/"]),
            ),
            (
                "/lvm/data",
                with_filesystem(block_object("/dev/dm-2", "/"), &["/data"]),
            ),
        ]);
        let devices = devices_below_root(&objects, &sysfs);
        std::fs::remove_dir_all(sysfs).unwrap();
        let expected = ["/dev/dm-1", "/dev/dm-0", "/dev/sdc2"];
        assert_eq!(devices, expected.map(str::to_owned).into());
    }
}

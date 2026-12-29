use rustix::fs::StatVfs;
use std::{
    collections::{HashMap, HashSet},
    thread,
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{timeout_at, Instant},
};

const SCAN_WAIT: Duration = Duration::from_millis(100);
const MAX_ANSWER_TIME: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Space {
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub used_percent: u64,
}

impl Space {
    fn from_stat(stat: &StatVfs) -> Option<Self> {
        let used_blocks = stat.f_blocks.saturating_sub(stat.f_bfree);
        let usable_blocks = used_blocks.saturating_add(stat.f_bavail);
        if stat.f_blocks == 0 || usable_blocks == 0 {
            return None;
        }
        Some(Self {
            total: stat.f_blocks.saturating_mul(stat.f_frsize),
            used: used_blocks.saturating_mul(stat.f_frsize),
            free: stat.f_bavail.saturating_mul(stat.f_frsize),
            used_percent: used_blocks.saturating_mul(100).div_ceil(usable_blocks),
        })
    }
}

fn read_space(path: &str) -> Option<Space> {
    Space::from_stat(&rustix::fs::statvfs(path).ok()?)
}

struct Request {
    started: Instant,
    answer: oneshot::Receiver<Option<Space>>,
}

impl Request {
    fn start(path: String, read_space: fn(&str) -> Option<Space>) -> Self {
        let (sender, answer) = oneshot::channel();
        // The runtime waits at exit for a tokio blocking task, and a dead server never answers.
        let _ = thread::Builder::new().spawn(move || sender.send(read_space(&path)));
        Self {
            started: Instant::now(),
            answer,
        }
    }
}

#[derive(Default)]
struct Mount {
    request: Option<Request>,
    space: Option<Space>,
}

impl Mount {
    async fn receive_answer(&mut self, deadline: Instant) {
        let Some(request) = &mut self.request else {
            return;
        };
        if let Ok(answer) = timeout_at(deadline, &mut request.answer).await {
            self.space = answer.ok().flatten();
            self.request = None;
        } else if request.started.elapsed() > MAX_ANSWER_TIME {
            self.space = None;
        }
    }
}

pub struct SpaceReader {
    read_space: fn(&str) -> Option<Space>,
    mounts: HashMap<String, Mount>,
}

impl Default for SpaceReader {
    fn default() -> Self {
        Self {
            read_space,
            mounts: HashMap::new(),
        }
    }
}

impl SpaceReader {
    pub async fn read(&mut self, paths: HashSet<String>) -> HashMap<String, Space> {
        self.mounts.retain(|path, _| paths.contains(path));
        for path in paths {
            let mount = self.mounts.entry(path.clone()).or_default();
            mount
                .request
                .get_or_insert_with(|| Request::start(path, self.read_space));
        }

        let deadline = Instant::now() + SCAN_WAIT;
        for mount in self.mounts.values_mut() {
            mount.receive_answer(deadline).await;
        }

        self.mounts
            .iter()
            .filter_map(|(path, mount)| Some((path.clone(), mount.space?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::StatVfsMountFlags;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn stat(blocks: u64, free_blocks: u64, available_blocks: u64) -> StatVfs {
        StatVfs {
            f_bsize: 4096,
            f_frsize: 4096,
            f_blocks: blocks,
            f_bfree: free_blocks,
            f_bavail: available_blocks,
            f_files: 0,
            f_ffree: 0,
            f_favail: 0,
            f_fsid: 0,
            f_flag: StatVfsMountFlags::empty(),
            f_namemax: 255,
        }
    }

    // The user compares the numbers with `df`. These are the numbers of two real filesystems, and `df` shows
    // 76% (btrfs) and 14% (vfat) for them. A percent of the total size gives 74% for the btrfs one.
    #[test]
    fn numbers_agree_with_df() {
        let btrfs = Space::from_stat(&stat(249_919_744, 65_824_225, 59_120_121)).unwrap();
        assert_eq!(btrfs.total, 1_023_671_271_424);
        assert_eq!(btrfs.used, 754_055_245_824);
        assert_eq!(btrfs.free, 242_156_015_616);
        assert_eq!(btrfs.used_percent, 76);

        let vfat = Space::from_stat(&stat(130_556, 113_472, 113_472)).unwrap();
        assert_eq!(vfat.used_percent, 14);
    }

    // ext4 keeps some blocks for root. When a user cannot write any more, the disk must show as full.
    #[test]
    fn disk_with_only_root_blocks_left_is_full() {
        let space = Space::from_stat(&stat(1000, 50, 0)).unwrap();
        assert_eq!(space.used_percent, 100);
    }

    // A FUSE server that does not implement statfs answers with zeros. "0%" would be a false number.
    #[test]
    fn filesystem_without_numbers_has_no_space() {
        assert_eq!(Space::from_stat(&stat(0, 0, 0)), None);
        assert_eq!(Space::from_stat(&stat(0, 0, 10)), None);
        assert_eq!(Space::from_stat(&stat(10, 10, 0)), None);
    }

    // The numbers come from a FUSE or network server, and the kernel does not check them.
    // A panic here stops the scan task, and the table never changes again.
    #[test]
    fn impossible_numbers_do_not_panic() {
        for blocks in [1, u64::MAX] {
            for free_blocks in [0, u64::MAX] {
                for available_blocks in [0, u64::MAX] {
                    let _ = Space::from_stat(&stat(blocks, free_blocks, available_blocks));
                }
            }
        }
    }

    // The other tests use made-up numbers. This one shows that the numbers really come from the filesystem,
    // and that a mount which goes away during the scan is not an error.
    #[test]
    fn real_filesystem_has_space_and_missing_path_has_none() {
        let space = read_space(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(space.total > 0);
        assert!(space.used <= space.total);
        assert_eq!(read_space("/no/such/path"), None);
    }

    const SPACE: Space = Space {
        total: 100,
        used: 40,
        free: 60,
        used_percent: 40,
    };
    const HANG: Duration = Duration::from_secs(20);
    const NO_HANG: Duration = Duration::from_secs(5);

    fn hang(_path: &str) -> Option<Space> {
        thread::sleep(HANG);
        None
    }

    fn answer_if_alive(path: &str) -> Option<Space> {
        if path == "/dead" {
            hang(path)
        } else {
            Some(SPACE)
        }
    }

    fn reader(read_space: fn(&str) -> Option<Space>) -> SpaceReader {
        SpaceReader {
            read_space,
            ..SpaceReader::default()
        }
    }

    fn paths<const N: usize>(paths: [&str; N]) -> HashSet<String> {
        paths.map(str::to_owned).into()
    }

    fn make_request_old(reader: &mut SpaceReader, path: &str) {
        let mount = reader.mounts.get_mut(path).unwrap();
        mount.request.as_mut().unwrap().started -= MAX_ANSWER_TIME * 2;
    }

    // statvfs on a network mount blocks while the server does not answer.
    // The list and the numbers of the other mounts must not wait for it.
    #[tokio::test]
    async fn dead_server_does_not_stop_other_mounts() {
        let start = Instant::now();
        let spaces = reader(answer_if_alive)
            .read(paths(["/dead", "/home", "/boot"]))
            .await;
        assert!(start.elapsed() < NO_HANG);
        assert_eq!(
            spaces,
            HashMap::from([("/home".to_owned(), SPACE), ("/boot".to_owned(), SPACE)])
        );
    }

    // A scan runs two times in a second. If each scan starts a new thread for a dead server,
    // the number of blocked threads grows until mmtui stops.
    #[tokio::test]
    async fn dead_server_gets_only_one_request() {
        static REQUESTS: AtomicUsize = AtomicUsize::new(0);
        fn count_and_hang(path: &str) -> Option<Space> {
            REQUESTS.fetch_add(1, Ordering::Relaxed);
            hang(path)
        }
        let mut reader = reader(count_and_hang);
        for _ in 0..3 {
            reader.read(paths(["/dead"])).await;
        }
        assert_eq!(REQUESTS.load(Ordering::Relaxed), 1);
    }

    // A cloud mount can need more time than one scan. The number must not go away and come back in each scan.
    // But when the server is dead for a long time, the old number is not true any more.
    #[tokio::test]
    async fn number_stays_while_server_is_slow_and_goes_away_when_it_is_dead() {
        let mut reader = reader(answer_if_alive);
        reader.read(paths(["/cloud"])).await;

        reader.read_space = hang;
        let slow = reader.read(paths(["/cloud"])).await;
        assert_eq!(slow.get("/cloud"), Some(&SPACE));

        make_request_old(&mut reader, "/cloud");
        let dead = reader.read(paths(["/cloud"])).await;
        assert_eq!(dead.get("/cloud"), None);
    }

    // An answer that comes after its own scan must show in the next scan.
    // Else a mount that is always slow never shows its number.
    #[tokio::test]
    async fn late_answer_shows_in_next_scan() {
        fn answer_late(path: &str) -> Option<Space> {
            thread::sleep(SCAN_WAIT * 3);
            answer_if_alive(path)
        }
        let mut reader = reader(answer_late);
        assert_eq!(reader.read(paths(["/cloud"])).await, HashMap::new());
        tokio::time::sleep(SCAN_WAIT * 5).await;
        let spaces = reader.read(paths(["/cloud"])).await;
        assert_eq!(spaces.get("/cloud"), Some(&SPACE));
    }

    // Two USB sticks can use the same mount path, one after the other.
    // The second one must not show the number of the first one.
    #[tokio::test]
    async fn number_goes_away_with_its_mount() {
        let mut reader = reader(answer_if_alive);
        assert_eq!(reader.read(paths(["/stick"])).await.len(), 1);
        reader.read(paths([])).await;
        reader.read_space = hang;
        assert_eq!(reader.read(paths(["/stick"])).await, HashMap::new());
    }

    // A tokio runtime waits at exit for its blocking tasks, without a limit.
    // `q` must work also while a dead server blocks a request.
    #[test]
    fn dead_server_does_not_stop_quit() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut reader = reader(hang);
        runtime.block_on(reader.read(paths(["/dead"])));
        assert!(reader.mounts.contains_key("/dead"));
        let start = Instant::now();
        drop(runtime);
        assert!(start.elapsed() < NO_HANG);
    }
}

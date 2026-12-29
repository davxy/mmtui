use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub fn processes_using(mounts: &[String]) -> BTreeMap<String, Vec<u32>> {
    let mut processes: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let process = entry.path();
        let uses_mount = used_paths(&process)
            .iter()
            .any(|path| mounts.iter().any(|mount| path.starts_with(mount)));
        if !uses_mount {
            continue;
        }
        if let Ok(name) = fs::read(process.join("comm")) {
            let name = String::from_utf8_lossy(&name).trim_end().to_owned();
            processes.entry(name).or_default().push(pid);
        }
    }
    processes
}

fn used_paths(process: &Path) -> Vec<PathBuf> {
    let open_files = fs::read_dir(process.join("fd"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|file| file.path());
    let mut paths: Vec<PathBuf> = [process.join("cwd"), process.join("root")]
        .into_iter()
        .chain(open_files)
        .filter_map(|link| fs::read_link(link).ok())
        .collect();

    let maps = fs::read(process.join("maps")).unwrap_or_default();
    paths.extend(
        String::from_utf8_lossy(&maps)
            .lines()
            .filter_map(|line| line.find('/').map(|start| PathBuf::from(&line[start..]))),
    );
    paths
}

pub fn message(dev: &str, processes: &BTreeMap<String, Vec<u32>>) -> String {
    if processes.is_empty() {
        return format!(
            "{dev} is busy: no process found (only root sees the processes of other users)"
        );
    }
    let programs: Vec<String> = processes
        .iter()
        .map(|(name, pids)| {
            let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
            format!("{name} ({})", pids.join(", "))
        })
        .collect();
    format!("{dev} is busy: {}", programs.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, process::Command};

    fn test_directory(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("mmtui-{}-{name}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        directory.canonicalize().unwrap()
    }

    fn mount_name(path: &Path) -> String {
        path.to_str().unwrap().to_owned()
    }

    fn uses(pid: u32, mounts: &[String]) -> bool {
        processes_using(mounts)
            .values()
            .flatten()
            .any(|&found| found == pid)
    }

    // A shell that stays in a directory of the disk is the usual cause of a busy device.
    // The user can stop the wrong program if a process of /mnt/disk2 is shown for /mnt/disk.
    #[test]
    fn process_is_found_by_current_directory_on_its_own_mount_only() {
        let directory = test_directory("busy-cwd");
        let (disk, disk2) = (directory.join("disk"), directory.join("disk2"));
        fs::create_dir_all(disk2.join("photos")).unwrap();
        let mut sleep = Command::new("sleep")
            .arg("60")
            .current_dir(disk2.join("photos"))
            .spawn()
            .unwrap();

        let on_disk = processes_using(&[mount_name(&disk)]);
        let on_disk2 = processes_using(&[mount_name(&disk2)]);
        sleep.kill().unwrap();
        sleep.wait().unwrap();
        fs::remove_dir_all(directory).unwrap();

        assert_eq!(on_disk, BTreeMap::new());
        assert_eq!(
            on_disk2,
            BTreeMap::from([("sleep".to_owned(), vec![sleep.id()])])
        );
    }

    // A player or an editor keeps a file open while its current directory is on another disk.
    // A device can have more than one mount point, and the file can be on any of them.
    #[test]
    fn process_is_found_by_open_file_on_any_mount_point() {
        let directory = test_directory("busy-file");
        let mounts = [mount_name(&directory.join("first")), mount_name(&directory)];
        let file = File::create(directory.join("video")).unwrap();
        let found_while_open = uses(std::process::id(), &mounts);
        drop(file);
        let found_after_close = uses(std::process::id(), &mounts);
        fs::remove_dir_all(directory).unwrap();

        assert!(found_while_open);
        assert!(!found_after_close);
    }

    // A program that was started from the disk has no open file there, only its mapped code.
    // This test program is such a program for the directory that contains it.
    #[test]
    fn process_is_found_by_mapped_file() {
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        let mount = mount_name(program.parent().unwrap());
        assert!(uses(std::process::id(), &[mount]));
    }

    // The status line is short, and programs such as zellij or a browser have many processes.
    // One name with all its process ids keeps the list short, and the user needs the ids for `kill`.
    #[test]
    fn message_shows_each_program_once_with_its_process_ids() {
        let processes = BTreeMap::from([
            ("zellij".to_owned(), vec![5522, 5527]),
            ("fish".to_owned(), vec![5501]),
        ]);
        assert_eq!(
            message("/dev/sdc2", &processes),
            "/dev/sdc2 is busy: fish (5501), zellij (5522, 5527)"
        );
    }

    // The kernel hides the files of other users' processes. The user must not think that nothing uses the device.
    #[test]
    fn message_without_process_tells_why_none_is_shown() {
        assert_eq!(
            message("/dev/sdc2", &BTreeMap::new()),
            "/dev/sdc2 is busy: no process found (only root sees the processes of other users)"
        );
    }
}

use crate::{busy, drives};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::{Alignment, Constraint, Flex, Layout},
    style::{Color, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, Padding, Paragraph, Row, Table, TableState, Widget, Wrap},
    Frame,
};
use std::{
    fmt::{self, Display, Formatter},
    future::Future,
};
use tokio::task::JoinHandle;

pub enum InputResult {
    None,
    Quit,
    QuitChangeDirectory(String),
}

#[derive(Default)]
pub struct Tui {
    ts: TableState,
    pub drv: Vec<drives::Drive>,
    selected: Option<drives::Block>,
    pub last_status: String,
    scan_error: Option<String>,
    passphrase_prompt: Option<PassphrasePrompt>,
    help_open: bool,
    operation: Option<Operation>,
}

struct Operation {
    task: JoinHandle<Result<Option<String>, Failure>>,
    change_directory: bool,
}

#[derive(Debug, Default)]
struct Failure {
    message: String,
    locked: Vec<drives::Block>,
}

impl Display for Failure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

struct PassphrasePrompt {
    block: drives::Block,
    passphrase: String,
    other_mounts: Vec<Mount>,
    change_directory: bool,
}

struct Mount {
    block: drives::Block,
    passphrase: Option<String>,
}

struct Ejection {
    drive_path: String,
    removal: drives::Removal,
    mounted: Vec<drives::Block>,
}

impl Mount {
    fn needs_passphrase(&self) -> bool {
        self.passphrase.is_none() && matches!(self.block.encryption, drives::Encryption::Locked)
    }

    async fn run(self) -> Result<String, drives::Error> {
        match self.passphrase {
            Some(passphrase) => drives::unlock_and_mount(&self.block, &passphrase).await,
            None => drives::mount(&self.block).await,
        }
    }
}

const HELP: [(&str, &str); 7] = [
    ("j/↓", "down"),
    ("k/↑", "up"),
    ("l/o/→/Enter", "cd"),
    ("m", "mount"),
    ("u", "unmount"),
    ("e", "eject"),
    ("q/Esc", "quit"),
];
const HELP_WIDTH: u16 = 24;
const PROMPT_HELP: &str = "Enter - Unlock⋮Esc - Cancel";
const MAX_MOUNT_TEXT_LENGTH: usize = 30;
const PERCENT_WIDTH: u16 = 4;

impl Tui {
    pub fn update(&mut self, scan: &Result<Vec<drives::Drive>, String>) {
        match scan {
            Ok(drives) => {
                self.drv.clone_from(drives);
                self.scan_error = None;
            }
            Err(error) => self.scan_error = Some(error.clone()),
        }
    }

    fn set_status(&mut self, res: Result<(), impl Display>) {
        self.last_status = match res.map_err(|error| error.to_string()) {
            Ok(()) => String::from("Ok"),
            Err(error) if error.starts_with("Error ") => error,
            Err(error) => format!("Error: {error}"),
        }
    }

    fn start<E: Display>(
        &mut self,
        progress: &str,
        operation: impl Future<Output = Result<(), E>> + Send + 'static,
    ) {
        self.start_mount(progress, false, async move {
            let result = operation.await;
            result.map(|()| None).map_err(|error| Failure {
                message: error.to_string(),
                ..Failure::default()
            })
        });
    }

    fn start_mount(
        &mut self,
        progress: &str,
        change_directory: bool,
        operation: impl Future<Output = Result<Option<String>, Failure>> + Send + 'static,
    ) {
        progress.clone_into(&mut self.last_status);
        self.operation = Some(Operation {
            task: tokio::spawn(operation),
            change_directory,
        });
    }

    fn selected_dev(&self) -> String {
        let selected = self.selected.as_ref();
        selected.map(|block| block.dev.clone()).unwrap_or_default()
    }

    fn targets(
        &self,
        selected: &drives::Block,
        can_change: fn(&drives::Block) -> bool,
    ) -> Vec<drives::Block> {
        if !selected.is_partitioned {
            return vec![selected.clone()];
        }
        self.partitions(selected)
            .filter(|block| can_change(block))
            .cloned()
            .collect()
    }

    fn partitions<'a>(
        &'a self,
        disk: &'a drives::Block,
    ) -> impl Iterator<Item = &'a drives::Block> {
        self.drv
            .iter()
            .flat_map(|drive| &drive.blocks)
            .filter(|block| block.is_partition_of(disk))
    }

    fn mount_selected(&mut self, selected: &drives::Block) {
        let targets = self.targets(selected, |block| block.can_mount() && !block.ignored);
        if targets.is_empty() {
            self.last_status = format!("Error: nothing to mount on {}", selected.dev);
            return;
        }
        self.mount(without_passphrase(targets), false);
    }

    fn mount(&mut self, mut mounts: Vec<Mount>, change_directory: bool) {
        if let Some(index) = mounts.iter().position(Mount::needs_passphrase) {
            self.passphrase_prompt = Some(PassphrasePrompt {
                block: mounts.remove(index).block,
                passphrase: String::new(),
                other_mounts: mounts,
                change_directory,
            });
            return;
        }
        let progress = if mounts.iter().any(|mount| mount.passphrase.is_some()) {
            "Unlocking..."
        } else {
            "Mounting..."
        };
        let operations = mounts
            .into_iter()
            .map(|mount| (mount.block.clone(), mount.run()))
            .collect();
        let selected_dev = self.selected_dev();
        self.start_mount(progress, change_directory, async move {
            let paths = run_in_order(&selected_dev, operations).await?;
            Ok(paths.into_iter().next())
        });
    }

    fn unmount_selected(&mut self, selected: &drives::Block) {
        let is_disk = selected.is_partitioned;
        if is_disk && self.partitions(selected).any(|block| block.holds_root) {
            self.last_status = format!("Error: {} has the root filesystem", selected.dev);
            return;
        }
        let targets = self.targets(selected, drives::Block::can_unmount);
        if targets.is_empty() {
            self.last_status = format!("Error: nothing to unmount on {}", selected.dev);
            return;
        }
        let operations = targets.into_iter().map(|block| {
            (block.clone(), async move {
                if is_disk {
                    drives::unmount_everywhere(&block).await
                } else {
                    drives::unmount(&block).await
                }
            })
        });
        let operations = operations.collect();
        let selected_dev = selected.dev.clone();
        self.start("Unmounting...", async move {
            run_in_order(&selected_dev, operations).await.map(|_| ())
        });
    }

    fn ejection(&self, selected: &drives::Block) -> Result<Ejection, String> {
        let drive = self
            .drv
            .iter()
            .find(|drive| drive.object_path == selected.drive_path);
        let Some((drive, removal)) = drive.and_then(|drive| Some((drive, drive.removal?))) else {
            return Err(format!("{} cannot be ejected", selected.dev));
        };
        if drive.blocks.iter().any(|block| block.holds_root) {
            return Err(format!(
                "the drive of {} has the root filesystem",
                selected.dev
            ));
        }
        let mounted = drive.blocks.iter().filter(|block| block.can_unmount());
        Ok(Ejection {
            drive_path: drive.object_path.clone(),
            removal,
            mounted: mounted.cloned().collect(),
        })
    }

    fn eject_selected(&mut self, selected: &drives::Block) {
        let ejection = match self.ejection(selected) {
            Ok(ejection) => ejection,
            Err(error) => {
                self.last_status = format!("Error: {error}");
                return;
            }
        };
        let selected_dev = selected.dev.clone();
        let unmount = |block: drives::Block| {
            (block.clone(), async move {
                drives::unmount_everywhere(&block).await
            })
        };
        let unmounts = ejection.mounted.into_iter().map(unmount).collect();
        self.start("Ejecting...", async move {
            let removal = drives::remove_drive(&ejection.drive_path, ejection.removal);
            unmount_and_remove(&selected_dev, unmounts, removal).await
        });
    }

    pub async fn finish_operation(&mut self) -> InputResult {
        let finished = self
            .operation
            .take_if(|operation| operation.task.is_finished());
        if let Some(operation) = finished {
            match operation.task.await {
                Ok(Ok(Some(path))) if operation.change_directory => {
                    return InputResult::QuitChangeDirectory(path);
                }
                Ok(result) => {
                    self.set_status(result.as_ref().map(|_| ()));
                    let locked = result.err().unwrap_or_default().locked;
                    if !locked.is_empty() {
                        self.mount(without_passphrase(locked), operation.change_directory);
                    }
                }
                Err(error) => self.last_status = format!("Error: {error}"),
            }
        }
        InputResult::None
    }

    pub fn input(&mut self, key: KeyEvent) -> InputResult {
        if self.help_open {
            self.help_open = false;
            return InputResult::None;
        }
        if self.operation.is_none() {
            self.last_status.clear();
        }
        if let Some(prompt) = &mut self.passphrase_prompt {
            match key.code {
                KeyCode::Char(character) => prompt.passphrase.push(character),
                KeyCode::Backspace => {
                    prompt.passphrase.pop();
                }
                KeyCode::Esc => self.passphrase_prompt = None,
                KeyCode::Enter => {
                    if let Some(prompt) = self.passphrase_prompt.take() {
                        let mut mounts = prompt.other_mounts;
                        mounts.push(Mount {
                            block: prompt.block,
                            passphrase: Some(prompt.passphrase),
                        });
                        self.mount(mounts, prompt.change_directory);
                    }
                }
                _ => {}
            }
            return InputResult::None;
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.ts.select_previous();
                self.selected = None;
                InputResult::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.ts.select_next();
                self.selected = None;
                InputResult::None
            }
            KeyCode::Char('m' | 'u' | 'e') if self.operation.is_some() => InputResult::None,
            KeyCode::Char('m' | 'u' | 'e')
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|block| block.object_path.is_empty()) =>
            {
                self.last_status = String::from("Error: not a udisks device");
                InputResult::None
            }
            KeyCode::Char('m') => {
                if let Some(b) = self.selected.clone() {
                    self.mount_selected(&b);
                }
                InputResult::None
            }
            KeyCode::Char('u') => {
                if let Some(b) = self.selected.clone() {
                    self.unmount_selected(&b);
                }
                InputResult::None
            }
            KeyCode::Char('e') => {
                if let Some(b) = self.selected.clone() {
                    self.eject_selected(&b);
                }
                InputResult::None
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l' | 'o') => {
                match self.selected.clone() {
                    Some(s) if s.mounted => {
                        InputResult::QuitChangeDirectory(s.mount.unwrap_or_default())
                    }
                    Some(_) if self.operation.is_some() => InputResult::None,
                    Some(block) if block.can_mount() => {
                        self.mount(without_passphrase(vec![block]), true);
                        InputResult::None
                    }
                    Some(_) => {
                        self.last_status = String::from("Error: not mounted");
                        InputResult::None
                    }
                    None => InputResult::Quit,
                }
            }
            KeyCode::Char('?') => {
                self.help_open = true;
                InputResult::None
            }
            KeyCode::Esc | KeyCode::Char('q') => InputResult::Quit,
            _ => InputResult::None,
        }
    }

    fn drive_model(&self, block: &drives::Block) -> Option<&str> {
        self.drv
            .iter()
            .find(|drive| drive.object_path == block.drive_path)
            .map(|drive| drive.model.as_str())
            .filter(|model| !model.is_empty())
    }

    fn details(&self, block: &drives::Block) -> impl Iterator<Item = Line<'static>> {
        let model = self.drive_model(block).map(str::to_owned);
        let usage = block
            .usage
            .as_ref()
            .map(|usage| format!("used {}   free {}", usage.used, usage.free));
        let model_and_usage: Vec<String> = model.into_iter().chain(usage).collect();
        let mount = block.mount.clone().filter(|_| block.mounted);
        [model_and_usage.join("   "), mount.unwrap_or_default()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .map(Line::from)
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let layout = Layout::default()
            .direction(ratatui::layout::Direction::Vertical)
            .constraints(vec![Constraint::Fill(1), Constraint::Length(3)])
            .split(frame.area());

        let block = Block::bordered()
            .title_bottom(Line::from(vec!["?".yellow().bold(), " help".white()]))
            .title_alignment(Alignment::Center)
            .padding(Padding::symmetric(1, 1))
            .border_type(BorderType::Rounded)
            .border_style(Color::Yellow);
        block.clone().render(layout[0], frame.buffer_mut());

        let rows: Vec<drives::Block> = self
            .drv
            .iter()
            .flat_map(|d| d.blocks.clone())
            .filter(|block| !block.ignored)
            .collect();

        if let Some(row) = self
            .selected
            .as_ref()
            .and_then(|selected| rows.iter().position(|row| same_device(row, selected)))
        {
            self.ts.select(Some(row));
        }

        if self.ts.selected().is_none() && !self.drv.is_empty() {
            self.ts.select(Some(0));
        }

        self.ts
            .selected()
            .and_then(|n| rows.get(n).cloned())
            .clone_into(&mut self.selected);

        let max_field_length = |field_length: fn(&drives::Block) -> usize| -> u16 {
            rows.iter()
                .map(field_length)
                .max()
                .unwrap_or(0)
                .try_into()
                .unwrap_or(0)
        };
        let table_area = block.inner(layout[0]);
        let max_dev_field_length = max_field_length(|r| r.dev.len());
        let max_label_field_length = max_field_length(|r| r.label.len());
        let max_fstype_field_length = max_field_length(|r| r.fstype.len());
        let max_mount_field_length = max_field_length(|r| short_mount_path(r).chars().count());
        let max_size_field_length = max_field_length(|r| r.size.len());

        let rows = rows.iter().map(|i| {
            let mount = short_mount_path(i);
            let percent = i.usage.as_ref().map(|usage| usage.percent.clone());
            Row::new(vec![
                Line::raw(i.dev.clone()),
                Line::raw(i.label.clone()),
                Line::raw(i.fstype.clone()),
                if i.mounted {
                    Line::raw(mount)
                } else {
                    Line::from(mount.dim())
                },
                Line::raw(i.size.clone()).right_aligned(),
                Line::raw(percent.unwrap_or_default()).right_aligned(),
            ])
        });
        let widths = [
            Constraint::Fill(max_dev_field_length.min(table_area.width / 3)),
            Constraint::Fill(max_label_field_length),
            Constraint::Fill(max_fstype_field_length),
            Constraint::Fill(max_mount_field_length),
            Constraint::Length(max_size_field_length),
            Constraint::Length(PERCENT_WIDTH),
        ];
        let table = Table::new(rows, widths)
            .row_highlight_style(Color::Green)
            .highlight_symbol(">");

        frame.render_stateful_widget(table, table_area, &mut self.ts);

        let status = match &self.scan_error {
            Some(error) => format!("Error: {error}"),
            None => self.last_status.clone(),
        };
        let mut info = vec![Line::from(status)];
        if let Some(selected) = &self.selected {
            info.extend(self.details(selected));
        }
        let info = Paragraph::new(info).wrap(Wrap { trim: true });
        frame.render_widget(info, layout[1]);

        if let Some(prompt) = &self.passphrase_prompt {
            draw_passphrase_prompt(frame, prompt);
        }
        if self.help_open {
            draw_help(frame);
        }

        // A label can contain an escape sequence, and ratatui sends it to the terminal.
        for cell in &mut frame.buffer_mut().content {
            let symbol = cell.symbol().replace(char::is_control, "\u{FFFD}");
            cell.set_symbol(&symbol);
        }
    }
}

fn without_passphrase(blocks: Vec<drives::Block>) -> Vec<Mount> {
    let mounts = blocks.into_iter().map(|block| Mount {
        block,
        passphrase: None,
    });
    mounts.collect()
}

async fn run_in_order<T>(
    selected_dev: &str,
    operations: Vec<(
        drives::Block,
        impl Future<Output = Result<T, drives::Error>>,
    )>,
) -> Result<Vec<T>, Failure> {
    let mut results = Vec::new();
    let mut errors = Vec::new();
    let mut locked = Vec::new();
    for (block, operation) in operations {
        match operation.await {
            Ok(result) => results.push(result),
            Err(error) => {
                if error.unlock_failed {
                    locked.push(block.clone());
                }
                errors.push(error_text(selected_dev, &block, error).await);
            }
        }
    }
    if errors.is_empty() {
        Ok(results)
    } else {
        Err(Failure {
            message: errors.join("; "),
            locked,
        })
    }
}

async fn unmount_and_remove(
    selected_dev: &str,
    unmounts: Vec<(
        drives::Block,
        impl Future<Output = Result<(), drives::Error>>,
    )>,
    removal: impl Future<Output = Result<(), drives::Error>>,
) -> Result<(), String> {
    run_in_order(selected_dev, unmounts)
        .await
        .map_err(|failure| failure.message)?;
    removal.await.map_err(|error| error.to_string())
}

async fn error_text(selected_dev: &str, block: &drives::Block, mut error: drives::Error) -> String {
    if error.cause == udisks2::Error::DeviceBusy {
        match drives::mount_points(block).await {
            Ok(mounts) => return busy::message(&block.dev, &busy::processes_using(&mounts)),
            Err(mount_points_error) => error = mount_points_error.into(),
        }
    }
    let text = error.to_string();
    if block.dev == selected_dev || text.contains(&block.dev) {
        text
    } else {
        let text = text.strip_prefix("Error ").unwrap_or(&text);
        format!("{}: {text}", block.dev)
    }
}

fn draw_help(frame: &mut Frame) {
    let lines: Vec<Line> = HELP
        .into_iter()
        .map(|(keys, action)| {
            Line::from(vec![format!(" {keys:<12}").yellow().bold(), action.into()])
        })
        .collect();
    draw_overlay(
        frame,
        Constraint::Length(HELP_WIDTH),
        "Keys".to_owned(),
        "Any key - Close",
        lines,
    );
}

fn draw_passphrase_prompt(frame: &mut Frame, prompt: &PassphrasePrompt) {
    let hidden_passphrase = "*".repeat(prompt.passphrase.chars().count());
    draw_overlay(
        frame,
        Constraint::Percentage(60),
        format!("Passphrase for {}", prompt.block.dev),
        PROMPT_HELP,
        vec![Line::from(hidden_passphrase)],
    );
}

fn draw_overlay(
    frame: &mut Frame,
    width: Constraint,
    title: String,
    bottom_title: &str,
    lines: Vec<Line>,
) {
    let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(frame.area());
    let [area] = Layout::horizontal([width]).flex(Flex::Center).areas(area);
    let block = Block::bordered()
        .title(Line::styled(title, Color::White))
        .title_bottom(bottom_title)
        .title_alignment(Alignment::Center)
        .border_type(BorderType::Rounded)
        .border_style(Color::Yellow);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn short_mount_path(block: &drives::Block) -> String {
    let path = block.mount.as_deref().unwrap_or_default();
    if path.chars().count() <= MAX_MOUNT_TEXT_LENGTH {
        return path.to_owned();
    }
    let start: String = path.chars().take(MAX_MOUNT_TEXT_LENGTH - 1).collect();
    format!("{start}…")
}

fn same_device(first: &drives::Block, second: &drives::Block) -> bool {
    // Rows from /proc/self/mounts and fstab have no udisks object path.
    if first.object_path.is_empty() {
        first.dev == second.dev && first.mount == second.mount
    } else {
        first.object_path == second.object_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::style::Modifier;
    use ratatui::{backend::TestBackend, Terminal};
    use tokio::sync::oneshot;

    fn tui_with_locked_luks_row() -> Tui {
        let block = drives::Block {
            object_path: "/org/freedesktop/UDisks2/block_devices/sdc2".to_owned(),
            drive_path: "/org/freedesktop/UDisks2/drives/disk".to_owned(),
            dev: "/dev/sdc2".to_owned(),
            label: String::new(),
            mount: None,
            fstype: "crypto_LUKS".to_owned(),
            mounted: false,
            size: String::new(),
            usage: None,
            encryption: drives::Encryption::Locked,
            ..drives::Block::default()
        };
        Tui {
            selected: Some(block),
            ..Tui::default()
        }
    }

    fn press(tui: &mut Tui, code: KeyCode) -> InputResult {
        tui.input(KeyEvent::from(code))
    }

    fn type_text(tui: &mut Tui, text: &str) {
        for character in text.chars() {
            press(tui, KeyCode::Char(character));
        }
    }

    // udisks cannot mount a locked device. `m` must ask for the passphrase of
    // the selected device and must not send a mount request.
    #[test]
    fn mount_of_locked_device_asks_for_passphrase() {
        let mut tui = tui_with_locked_luks_row();
        press(&mut tui, KeyCode::Char('m'));
        let prompt = tui.passphrase_prompt.expect("no passphrase prompt");
        assert_eq!(prompt.block.dev, "/dev/sdc2");
        assert_eq!(tui.last_status, "");
    }

    // A passphrase can contain command keys, for example `q`. In the prompt
    // they must become passphrase text, and must not quit or start a command.
    #[test]
    fn prompt_takes_command_keys_as_passphrase_text() {
        let mut tui = tui_with_locked_luks_row();
        press(&mut tui, KeyCode::Char('m'));
        for character in "?qmuejkl".chars() {
            let result = press(&mut tui, KeyCode::Char(character));
            assert!(matches!(result, InputResult::None));
        }
        press(&mut tui, KeyCode::Backspace);
        let prompt = tui.passphrase_prompt.expect("prompt closed");
        assert_eq!(prompt.passphrase, "?qmuejk");
    }

    // Esc must cancel: no unlock request (it sets a status), and the normal
    // keys work again.
    #[test]
    fn escape_closes_prompt_without_unlock() {
        let mut tui = tui_with_locked_luks_row();
        press(&mut tui, KeyCode::Char('m'));
        type_text(&mut tui, "secret");
        let result = press(&mut tui, KeyCode::Esc);
        assert!(matches!(result, InputResult::None));
        assert!(tui.passphrase_prompt.is_none());
        assert_eq!(tui.last_status, "");
        assert!(matches!(
            press(&mut tui, KeyCode::Char('q')),
            InputResult::Quit
        ));
    }

    fn render_row(dev: &str, mount: &str, terminal_width: u16) -> String {
        let mut tui = Tui {
            drv: vec![drives::Drive {
                object_path: "/drive".to_owned(),
                model: String::new(),
                removal: None,
                removable: false,
                blocks: vec![drives::Block {
                    object_path: String::new(),
                    drive_path: "/drive".to_owned(),
                    dev: dev.to_owned(),
                    label: "photos".to_owned(),
                    mount: Some(mount.to_owned()),
                    fstype: "exfat".to_owned(),
                    mounted: true,
                    size: "64 GB".to_owned(),
                    usage: None,
                    encryption: drives::Encryption::Unencrypted,
                    ..drives::Block::default()
                }],
            }],
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(terminal_width, 20)).unwrap();
        terminal.draw(|frame| tui.draw(frame)).unwrap();

        let buffer = terminal.backend().buffer();
        buffer
            .content
            .chunks(buffer.area.width.into())
            .map(|line| line.iter().map(ratatui::buffer::Cell::symbol).collect())
            .find(|line: &String| line.starts_with("│ >"))
            .unwrap()
    }

    fn column(row: &str, text: &str) -> usize {
        row.find(text).expect(text)
    }

    // The user identifies a device by its label and fstype.
    // A mount path of up to 30 characters must stay visible in full.
    #[test]
    fn row_shows_fstype_between_label_and_full_mount_path() {
        let row = render_row("/dev/sda1", "/run/media/user/photos", 100);
        assert!(column(&row, "photos") < column(&row, "exfat"));
        assert!(column(&row, "exfat") < column(&row, "/run/media/user/photos"));
    }

    // The free width goes to all columns, in proportion to the length of their content.
    // A short label must not get as much width as a long mount path.
    #[test]
    fn free_width_follows_content_length() {
        let row = render_row("/dev/sda1", "/run/media/user/photos", 100);
        let dev_width = column(&row, "photos") - column(&row, "/dev/sda1");
        let label_width = column(&row, "exfat") - column(&row, "photos");
        let mount_width = column(&row, "64 GB") - column(&row, "/run/media/user/photos");
        assert!(dev_width > "/dev/sda1 ".len());
        assert!(label_width < dev_width);
        assert!(dev_width < mount_width);
    }

    // Network mounts (sshfs, NFS) have long dev names.
    // The other columns must stay visible, mainly the mount path, because `l` goes to it.
    #[test]
    fn long_dev_name_does_not_hide_other_columns() {
        let row = render_row(
            "user@fileserver.example.com:/srv/share",
            "/run/media/user/photos",
            80,
        );
        assert!(column(&row, "photos") < column(&row, "exfat"));
        assert!(column(&row, "exfat") < column(&row, "/run/media/user/photos"));
    }

    // The mount column gets its width from the text in the table, not from the full path.
    // Else a long path still takes the width from the other columns, and they move when it gets mounted.
    #[test]
    fn mount_column_width_follows_short_text() {
        let uuid_path = "/run/media/user/d06c58e9-6860-4a35-a0c0-acd309f8854e";
        let long_path_row = render_row("/dev/sda1", uuid_path, 100);
        let path_of_30_characters_row =
            render_row("/dev/sda1", "/run/media/user/d06c58e9-68601", 100);
        assert_eq!(
            column(&long_path_row, "exfat"),
            column(&path_of_30_characters_row, "exfat")
        );
    }

    fn block(object_path: &str, dev: &str, mount: Option<&str>) -> drives::Block {
        drives::Block {
            object_path: object_path.to_owned(),
            drive_path: String::new(),
            dev: dev.to_owned(),
            label: String::new(),
            mount: mount.map(str::to_owned),
            fstype: String::new(),
            mounted: mount.is_some(),
            size: String::new(),
            usage: None,
            encryption: drives::Encryption::Unencrypted,
            ..drives::Block::default()
        }
    }

    fn udisks_block(dev: &str, mount: Option<&str>) -> drives::Block {
        let object_path = dev.replace("/dev/", "/org/freedesktop/UDisks2/block_devices/");
        block(&object_path, dev, mount)
    }

    fn fstab_block(dev: &str, mount: &str) -> drives::Block {
        block("", dev, Some(mount))
    }

    fn drive(blocks: Vec<drives::Block>) -> drives::Drive {
        drives::Drive {
            object_path: String::new(),
            model: String::new(),
            removal: None,
            removable: false,
            blocks,
        }
    }

    fn drive_with_model(object_path: &str, model: &str, dev: &str) -> drives::Drive {
        drives::Drive {
            object_path: object_path.to_owned(),
            model: model.to_owned(),
            removal: None,
            removable: false,
            blocks: vec![drives::Block {
                drive_path: object_path.to_owned(),
                ..udisks_block(dev, None)
            }],
        }
    }

    fn draw(tui: &mut Tui) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| tui.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content
            .chunks(buffer.area.width.into())
            .map(|line| {
                line.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn details(tui: &mut Tui) -> Vec<String> {
        let screen = draw(tui);
        let (_, after_table) = screen.split_once("? help").unwrap();
        after_table
            .trim_end()
            .lines()
            .skip(2)
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    fn show(tui: &mut Tui, blocks: Vec<drives::Block>) {
        tui.drv = vec![drive(blocks)];
        draw(tui);
    }

    fn selected(tui: &Tui) -> &drives::Block {
        tui.selected.as_ref().unwrap()
    }

    // A device can appear while the user looks at the list. `m`, `u` and `e` act on the selected row,
    // so the cursor must stay on the device that the user selected, also when that device gets mounted.
    #[test]
    fn selection_stays_on_device_when_rows_move() {
        let mut tui = Tui::default();
        let rows = vec![
            udisks_block("/dev/sdb1", None),
            udisks_block("/dev/sdc1", None),
        ];
        show(&mut tui, rows.clone());
        tui.input(KeyCode::Down.into());
        show(&mut tui, rows);

        let new_device = udisks_block("/dev/sda1", None);
        let rows = vec![
            new_device,
            udisks_block("/dev/sdb1", None),
            udisks_block("/dev/sdc1", Some("/mnt/c")),
        ];
        show(&mut tui, rows);
        assert_eq!(selected(&tui).dev, "/dev/sdc1");
    }

    // The cursor follows the device from one frame to the next, but a key must still move it.
    #[test]
    fn down_key_moves_to_next_device() {
        let mut tui = Tui::default();
        let blocks = vec![
            udisks_block("/dev/sda1", None),
            udisks_block("/dev/sdb1", None),
        ];
        show(&mut tui, blocks.clone());
        tui.input(KeyCode::Down.into());
        show(&mut tui, blocks);
        assert_eq!(selected(&tui).dev, "/dev/sdb1");
    }

    // fstab can have many lines with the same dev, for example btrfs subvolumes.
    // These rows have no udisks object path, so only the mount path tells them apart.
    #[test]
    fn fstab_rows_with_same_dev_stay_apart() {
        let mut tui = Tui::default();
        let subvolumes = vec![
            fstab_block("UUID=1234", "/home"),
            fstab_block("UUID=1234", "/var/log"),
        ];
        show(&mut tui, subvolumes.clone());
        tui.input(KeyCode::Down.into());
        show(&mut tui, subvolumes.clone());

        show(
            &mut tui,
            [vec![udisks_block("/dev/sda1", None)], subvolumes].concat(),
        );
        assert_eq!(selected(&tui).mount.as_deref(), Some("/var/log"));
    }

    // A device name such as /dev/sdc1 does not tell which disk or stick the row is.
    // The details must show the model of the drive of the selected row, not of another drive.
    // The other fields are already in the table, and a second copy makes the model hard to find.
    #[test]
    fn details_show_only_model_of_selected_drive() {
        let mut tui = Tui {
            drv: vec![
                drive_with_model("/disk", "WDC WD30EFRX-68EUZN0", "/dev/sda1"),
                drive_with_model("/stick", "SanDisk 3.2Gen1", "/dev/sdc1"),
            ],
            ..Tui::default()
        };
        draw(&mut tui);
        tui.input(KeyCode::Down.into());
        assert_eq!(details(&mut tui), ["SanDisk 3.2Gen1"]);
    }

    // Loop devices and fstab lines have no udisks drive. An empty line for the model is only noise.
    #[test]
    fn details_have_no_gap_without_drive_model() {
        let mut tui = Tui::default();
        show(&mut tui, vec![fstab_block("UUID=1234", "/home")]);
        assert_eq!(details(&mut tui), ["/home"]);
    }

    // A device that is not mounted has no mount to describe, so a text for this state is only noise.
    // The path of an fstab line is already in the table. A real mount must still show.
    #[test]
    fn details_have_mount_path_only_for_mounted_device() {
        let not_mounted_fstab_line = drives::Block {
            mounted: false,
            ..fstab_block("UUID=1234", "/mnt/backup")
        };
        for row in [udisks_block("/dev/sdc1", None), not_mounted_fstab_line] {
            let mut tui = Tui::default();
            show(&mut tui, vec![row]);
            assert_eq!(details(&mut tui), [""; 0]);
        }

        let mut tui = Tui::default();
        show(&mut tui, vec![udisks_block("/dev/sda1", Some("/mnt/data"))]);
        assert_eq!(details(&mut tui), ["/mnt/data"]);
    }

    fn block_with_usage(dev: &str, size: &str, percent: &str) -> drives::Block {
        drives::Block {
            size: size.to_owned(),
            usage: Some(drives::Usage {
                used: "67 MiB".to_owned(),
                free: "443 MiB".to_owned(),
                percent: percent.to_owned(),
            }),
            ..udisks_block(dev, Some("/mnt/data"))
        }
    }

    // The user looks for the disk that is almost full. The numbers are easy to compare
    // only when they end in the same column. The space of a device that is not mounted is not known.
    #[test]
    fn table_shows_used_percent_in_one_column() {
        let not_mounted = drives::Block {
            size: "58 GiB".to_owned(),
            ..udisks_block("/dev/sdc1", None)
        };
        let rows = vec![
            block_with_usage("/dev/sda1", "511 MiB", "7%"),
            block_with_usage("/dev/sdb1", "4.0 TiB", "100%"),
            not_mounted,
        ];
        let mut tui = Tui {
            drv: vec![drive(rows)],
            ..Tui::default()
        };
        let screen = draw(&mut tui);
        let row = |dev: &str| {
            let row = screen
                .lines()
                .find(|line| line.starts_with('│') && line.contains(dev))
                .unwrap();
            row.trim_end_matches('│').trim_end().to_owned()
        };
        assert!(row("/dev/sda1").ends_with("511 MiB   7%"), "{screen}");
        assert!(row("/dev/sdb1").ends_with("4.0 TiB 100%"), "{screen}");
        assert!(row("/dev/sdc1").ends_with("58 GiB"), "{screen}");
        let end = |text: &str| {
            let row = row(&text[..9]);
            let size = &text[10..];
            row[..row.find(size).unwrap() + size.len()].chars().count()
        };
        assert_eq!(end("/dev/sda1 511 MiB"), end("/dev/sdc1 58 GiB"));
    }

    // The percent in the table does not tell if a large file fits. The details have the exact numbers.
    #[test]
    fn details_show_model_used_and_free_space_and_mount_path() {
        let mut stick = drive_with_model("/stick", "SanDisk 3.2Gen1", "/dev/sdc1");
        stick.blocks = vec![drives::Block {
            drive_path: stick.object_path.clone(),
            ..block_with_usage("/dev/sdc1", "511 MiB", "14%")
        }];
        let mut tui = Tui {
            drv: vec![stick],
            ..Tui::default()
        };
        assert_eq!(
            details(&mut tui),
            ["SanDisk 3.2Gen1   used 67 MiB   free 443 MiB", "/mnt/data"]
        );
    }

    // A disk image can have any bytes in its label, and the label can become a part of the mount path.
    // An escape sequence that reaches the terminal can change the screen, for example hide a device.
    #[test]
    fn details_have_no_control_characters() {
        let mut tui = Tui::default();
        show(
            &mut tui,
            vec![udisks_block("/dev/sdc1", Some("/mnt/a\u{1b}[2Jb\tc"))],
        );
        assert_eq!(details(&mut tui), ["/mnt/a\u{FFFD}[2Jb\u{FFFD}c"]);
    }

    // The label of a stick comes from outside, and an error message can contain a name or a path.
    // An escape sequence in any text can change the full screen, so a clean table alone is not sufficient.
    #[test]
    fn no_text_sends_control_characters_to_the_terminal() {
        let text = || "a\u{1b}[2Jb\u{9b}c\td".to_owned();
        let check = |tui: &mut Tui, places: &str| {
            let screen = draw(tui);
            let shown = screen.matches("a\u{FFFD}[2Jb\u{FFFD}c\u{FFFD}d").count();
            assert_eq!(shown, places.split(", ").count(), "{places}: {screen:?}");
            let has_control_character = screen.lines().any(|line| line.contains(char::is_control));
            assert!(!has_control_character, "{places}: {screen:?}");
        };
        let block = drives::Block {
            label: text(),
            fstype: text(),
            ..udisks_block(&text(), Some(&text()))
        };
        let mut tui = Tui {
            drv: vec![drive(vec![block.clone()])],
            last_status: text(),
            ..Tui::default()
        };
        check(&mut tui, "device, label, type, path, details, status");
        tui.scan_error = Some(text());
        check(&mut tui, "device, label, type, path, details, scan error");
        tui.passphrase_prompt = Some(PassphrasePrompt {
            block,
            passphrase: String::new(),
            other_mounts: Vec::new(),
            change_directory: false,
        });
        check(
            &mut tui,
            "device, label, type, path, details, scan error, prompt",
        );
    }

    // The file manager needs the real path. A path with a replacement character does not exist.
    #[test]
    fn cd_path_keeps_control_characters() {
        let mut tui = Tui::default();
        show(
            &mut tui,
            vec![udisks_block("/dev/sdc1", Some("/mnt/a\u{1b}b"))],
        );
        let result = tui.input(KeyCode::Right.into());
        assert!(
            matches!(result, InputResult::QuitChangeDirectory(path) if path == "/mnt/a\u{1b}b")
        );
    }

    // The details need only two lines. In a small terminal each line more is one device less in the table.
    #[test]
    fn table_uses_all_lines_that_details_do_not_need() {
        let devices: Vec<String> = (1..=13).map(|number| format!("/dev/sda{number}")).collect();
        let rows = devices.iter().map(|dev| udisks_block(dev, None)).collect();
        let mut tui = Tui::default();
        show(&mut tui, rows);
        let screen = draw(&mut tui);
        assert!(screen.contains("/dev/sda13"), "{screen}");
    }

    // udisks can stop or fail. The user must see why the list is empty or old.
    #[test]
    fn scan_error_shows_until_next_good_scan() {
        let mut tui = Tui::default();
        let good_scan = Ok(vec![drive(vec![udisks_block("/dev/sda1", None)])]);
        tui.update(&good_scan);
        tui.update(&Err("udisks is not running".to_owned()));
        let screen = draw(&mut tui);
        assert!(screen.contains("Error: udisks is not running"));
        assert!(screen.contains("/dev/sda1"));

        tui.update(&good_scan);
        assert!(!draw(&mut tui).contains("Error"));
    }

    // A message is the result of the last action. If it stays after the next key,
    // an old error looks like the result of the new action.
    #[test]
    fn key_clears_old_message() {
        let mut tui = Tui {
            last_status: "Error: not mounted".to_owned(),
            ..Tui::default()
        };
        tui.input(KeyCode::Down.into());
        assert_eq!(tui.last_status, "");
    }

    // The user knows the keys after some days, and then a permanent list only uses space.
    // The border must still tell a new user which key shows the list.
    #[test]
    fn border_shows_only_the_key_for_help() {
        let screen = draw(&mut Tui::default());
        let border = screen.lines().find(|line| line.starts_with('╰')).unwrap();
        assert!(border.contains("? help"), "{screen}");
        assert!(!screen.contains("unmount"), "{screen}");
    }

    // A title that never changes tells the user nothing about the devices.
    #[test]
    fn top_border_has_no_text() {
        let screen = draw(&mut Tui::default());
        let border = screen.lines().next().unwrap();
        assert_eq!(border, format!("╭{}╮", "─".repeat(78)));
    }

    // The help is the only place that shows the keys. A key that is not there, or that the border cuts,
    // is a key that the user cannot find.
    #[test]
    fn help_shows_all_keys_with_one_action_in_each_line() {
        let mut tui = Tui::default();
        press(&mut tui, KeyCode::Char('?'));
        let screen = draw(&mut tui);
        let lines: Vec<String> = screen
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        for help in [
            "│ j/↓ down │",
            "│ k/↑ up │",
            "│ l/o/→/Enter cd │",
            "│ m mount │",
            "│ u unmount │",
            "│ e eject │",
            "│ q/Esc quit │",
        ] {
            assert!(lines.iter().any(|line| line.contains(help)), "{screen}");
        }
    }

    // The help must be easy to read: the keys have a different style from the actions.
    #[test]
    fn help_has_marked_keys() {
        let mut tui = Tui::default();
        press(&mut tui, KeyCode::Char('?'));
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| tui.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let key = table_cell(buffer, "j/↓");
        let action = table_cell(buffer, "down");
        assert_eq!(key.fg, Color::Yellow);
        assert!(key.modifier.contains(Modifier::BOLD));
        assert_ne!(action.fg, Color::Yellow);
        assert!(!action.modifier.contains(Modifier::BOLD));
    }

    // The help can hide the selected row. A key that also acts on this row can unmount a device
    // that the user does not see. The result of an operation can arrive while the help is open,
    // and the user must be able to read it after the help closes.
    #[test]
    fn any_key_closes_help_and_does_nothing_else() {
        for code in [
            KeyCode::Char('?'),
            KeyCode::Char('m'),
            KeyCode::Char('u'),
            KeyCode::Char('e'),
            KeyCode::Char('l'),
            KeyCode::Char('q'),
            KeyCode::Char('x'),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Esc,
        ] {
            let mut tui = tui_with_locked_luks_row();
            press(&mut tui, KeyCode::Char('?'));
            assert!(tui.help_open);
            tui.last_status = "Error: The operation failed".to_owned();

            let result = press(&mut tui, code);
            assert!(!tui.help_open, "{code}");
            assert!(matches!(result, InputResult::None), "{code}");
            assert_eq!(tui.last_status, "Error: The operation failed", "{code}");
            assert!(tui.passphrase_prompt.is_none(), "{code}");
            assert!(tui.operation.is_none(), "{code}");
            assert_eq!(selected(&tui).dev, "/dev/sdc2", "{code}");
        }
    }

    // The help shows → for CD.
    #[test]
    fn right_key_changes_directory() {
        let mut tui = Tui::default();
        show(&mut tui, vec![udisks_block("/dev/sda1", Some("/mnt/a"))]);
        let result = tui.input(KeyCode::Right.into());
        assert!(matches!(result, InputResult::QuitChangeDirectory(path) if path == "/mnt/a"));
    }

    // A row that is not mounted has no mount path (udisks), or a path where nothing is mounted (fstab).
    // `l` must not quit to that path. The user must see why nothing happens.
    #[test]
    fn cd_on_row_that_is_not_mounted_shows_why() {
        let not_mounted_fstab_line = drives::Block {
            mounted: false,
            ..fstab_block("UUID=1234", "/mnt/data")
        };
        for row in [udisks_block("/dev/sdc1", None), not_mounted_fstab_line] {
            let mut tui = Tui::default();
            show(&mut tui, vec![row]);
            assert!(matches!(
                tui.input(KeyCode::Char('l').into()),
                InputResult::None
            ));
            assert_eq!(tui.last_status, "Error: not mounted");
        }
    }

    fn table_cell<'a>(buffer: &'a Buffer, text: &str) -> &'a Cell {
        for y in 0..buffer.area.height {
            let line: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if let Some(byte) = line.find(text).filter(|_| line.starts_with('│')) {
                let x = u16::try_from(line[..byte].chars().count()).unwrap();
                return &buffer[(x, y)];
            }
        }
        panic!("no table row with {text}")
    }

    // The M/O column took width and had no legend. The path style shows the state instead:
    // a path where nothing is mounted (fstab) is dim, also on the selected row.
    #[test]
    fn path_where_nothing_is_mounted_is_dim() {
        let not_mounted_fstab_line = drives::Block {
            mounted: false,
            ..fstab_block("UUID=1234", "/mnt/backup")
        };
        let mut tui = Tui::default();
        show(
            &mut tui,
            vec![
                udisks_block("/dev/sda1", Some("/mnt/data")),
                not_mounted_fstab_line,
            ],
        );
        tui.input(KeyCode::Down.into());

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| tui.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mounted = table_cell(buffer, "/mnt/data");
        let not_mounted = table_cell(buffer, "/mnt/backup");
        assert!(!mounted.modifier.contains(Modifier::DIM));
        assert!(not_mounted.modifier.contains(Modifier::DIM));
        assert_eq!(not_mounted.fg, Color::Green, "not the selected row");

        let screen = draw(&mut tui);
        for path in ["/mnt/data", "/mnt/backup"] {
            let row = screen
                .lines()
                .find(|line| line.starts_with('│') && line.contains(path))
                .unwrap();
            assert!(
                row.trim_end_matches('│').trim_end().ends_with(path),
                "{row}"
            );
        }
    }

    // udisks names the mount directory of a filesystem without a label by its UUID, so the path is long.
    // The table shows only the start of a long path, but `l` must still go to the full path,
    // and the details are the only place where the user can read it.
    #[test]
    fn long_mount_path_is_short_in_table_but_full_for_cd_and_details() {
        let mut tui = Tui::default();
        let uuid_path = "/run/media/user/d06c58e9-6860-4a35-a0c0-acd309f8854e";
        show(&mut tui, vec![udisks_block("/dev/sdc1", Some(uuid_path))]);
        assert!(draw(&mut tui).contains("/run/media/user/d06c58e9-6860…"));
        assert_eq!(details(&mut tui), [uuid_path]);
        let result = tui.input(KeyCode::Right.into());
        assert!(matches!(result, InputResult::QuitChangeDirectory(path) if path == uuid_path));
    }

    // A label can have characters of more than one byte. A cut inside a character stops the program.
    #[test]
    fn long_mount_path_is_cut_between_characters() {
        let block = udisks_block("/dev/sdc1", Some("/run/media/user/Фотографии отпуск 2024"));
        assert_eq!(short_mount_path(&block), "/run/media/user/Фотографии от…");
    }

    // An unmount of a slow USB stick must first write its cache, and a LUKS unlock must derive the key.
    // During that time the user must see that the operation runs, and the keys must still work.
    #[tokio::test]
    async fn screen_and_keys_work_while_operation_runs() {
        let mut tui = Tui::default();
        let rows = vec![
            udisks_block("/dev/sda1", None),
            udisks_block("/dev/sdb1", None),
        ];
        show(&mut tui, rows.clone());
        let (end_operation, operation_ended) = oneshot::channel();
        tui.start("Unmounting...", async { operation_ended.await.unwrap() });

        tui.input(KeyCode::Down.into());
        show(&mut tui, rows);
        assert_eq!(selected(&tui).dev, "/dev/sdb1");
        assert!(draw(&mut tui).contains("Unmounting..."));

        end_operation.send(Err(udisks2::Error::Failed)).unwrap();
        tokio::task::yield_now().await;
        tui.finish_operation().await;
        assert!(draw(&mut tui).contains("Error: The operation failed"));
    }

    // A second operation would replace the result of the first in the status line, and the user could miss an error.
    // A udisks call can hang (a polkit password request that the terminal does not show), so `q` must still work.
    #[tokio::test]
    async fn mount_keys_do_nothing_but_quit_works_while_operation_runs() {
        let mut tui = Tui::default();
        let fake_device = "/org/freedesktop/UDisks2/block_devices/mmtui_test";
        show(&mut tui, vec![block(fake_device, "/dev/mmtui_test", None)]);
        let (_end_operation, operation_ended) = oneshot::channel::<udisks2::Result<()>>();
        tui.start("Unmounting...", async { operation_ended.await.unwrap() });

        for key in ['m', 'u', 'e'] {
            tui.input(KeyCode::Char(key).into());
            assert_eq!(tui.last_status, "Unmounting...");
        }
        assert!(matches!(
            tui.input(KeyCode::Char('q').into()),
            InputResult::Quit
        ));
    }

    // Rows from /proc/self/mounts and fstab (FUSE and network mounts, fstab lines) have no udisks object.
    // A udisks call on them fails with a parse error that does not tell the user why.
    #[tokio::test]
    async fn mount_keys_on_row_that_udisks_does_not_know_show_why() {
        let mut tui = Tui::default();
        show(&mut tui, vec![fstab_block("UUID=1234", "/mnt/data")]);
        for key in ['m', 'u', 'e'] {
            tui.input(KeyCode::Char(key).into());
            assert_eq!(tui.last_status, "Error: not a udisks device");
            assert!(tui.operation.is_none());
        }
    }

    // The status line must show the text of an error, not its debug structure.
    #[test]
    fn status_shows_text_of_error() {
        let mut tui = Tui::default();
        let error = udisks2::Error::Zbus(udisks2::zbus::Error::InterfaceNotFound);
        tui.set_status(Err(error));
        assert_eq!(tui.last_status, "Error: Interface not found");
    }

    // Many udisks texts start with "Error", and "Error: Error" looks like a fault of mmtui.
    #[test]
    fn status_has_the_word_error_only_once() {
        let mut tui = Tui::default();
        for (error, status) in [
            (
                "Error unlocking /dev/sda2: bad",
                "Error unlocking /dev/sda2: bad",
            ),
            ("Not authorized", "Error: Not authorized"),
        ] {
            tui.set_status(Err(error));
            assert_eq!(tui.last_status, status);
        }
    }

    // On a full disk the user must see which partition failed. udisks names an open LUKS partition only
    // by its cleartext device, which the table does not show.
    #[tokio::test]
    async fn error_names_the_partition_once() {
        let cases = [
            (
                "/dev/mmtui_test",
                "Error unmounting /dev/mmtui_test1: bad",
                "Error unmounting /dev/mmtui_test1: bad",
            ),
            (
                "/dev/mmtui_test",
                "Error mounting /dev/dm-0: bad",
                "/dev/mmtui_test1: mounting /dev/dm-0: bad",
            ),
            (
                "/dev/mmtui_test",
                "Not authorized",
                "/dev/mmtui_test1: Not authorized",
            ),
            (
                "/dev/mmtui_test1",
                "Error mounting /dev/dm-0: bad",
                "Error mounting /dev/dm-0: bad",
            ),
        ];
        let block = partition(1, drives::Filesystem::Mounted);
        for (selected_dev, text, expected) in cases {
            let error = drives::Error {
                cause: udisks2::Error::Failed,
                text: Some(text.to_owned()),
                unlock_failed: false,
            };
            assert_eq!(error_text(selected_dev, &block, error).await, expected);
        }
    }

    fn test_disk() -> drives::Block {
        drives::Block {
            is_partitioned: true,
            ..udisks_block("/dev/mmtui_test", None)
        }
    }

    fn partition(number: u8, filesystem: drives::Filesystem) -> drives::Block {
        drives::Block {
            partition_table: Some(test_disk().object_path),
            filesystem,
            ..udisks_block(&format!("/dev/mmtui_test{number}"), None)
        }
    }

    fn locked_partition(number: u8) -> drives::Block {
        drives::Block {
            encryption: drives::Encryption::Locked,
            ..partition(number, drives::Filesystem::Missing)
        }
    }

    fn tui_with_disk(partitions: Vec<drives::Block>) -> Tui {
        let mut tui = Tui::default();
        show(&mut tui, [vec![test_disk()], partitions].concat());
        assert!(selected(&tui).is_partitioned);
        tui
    }

    fn enter_passphrase(tui: &mut Tui, dev: &str, passphrase: &str) {
        let prompt = tui.passphrase_prompt.as_ref().expect("no prompt");
        assert_eq!(prompt.block.dev, dev);
        assert_eq!(prompt.passphrase, "");
        assert!(tui.operation.is_none());
        type_text(tui, passphrase);
        press(tui, KeyCode::Enter);
    }

    // A disk has no filesystem of its own, so `m` and `u` on it are for its partitions.
    // A partition that is already in the wanted state gives a false error, and a swap partition too.
    // A partition of another disk must never change.
    #[test]
    fn keys_on_disk_are_for_its_partitions_that_can_change() {
        use drives::Filesystem::{Missing, Mounted, NotMounted};
        let of_other_disk = |filesystem| drives::Block {
            partition_table: Some("/other".to_owned()),
            ..partition(9, filesystem)
        };
        let tui = tui_with_disk(vec![
            partition(1, NotMounted),
            partition(2, Mounted),
            partition(3, Missing),
            locked_partition(4),
            of_other_disk(NotMounted),
            of_other_disk(Mounted),
        ]);
        let targets = |can_change| -> Vec<String> {
            let targets = tui.targets(selected(&tui), can_change);
            targets.into_iter().map(|block| block.dev).collect()
        };
        assert_eq!(
            targets(drives::Block::can_mount),
            ["/dev/mmtui_test1", "/dev/mmtui_test4"]
        );
        assert_eq!(targets(drives::Block::can_unmount), ["/dev/mmtui_test2"]);
    }

    // On a row that is not a partitioned disk, udisks decides if the operation is possible.
    // Its error tells the user more than a list of targets that is empty.
    #[test]
    fn keys_on_other_rows_are_for_the_row_itself() {
        let tui = tui_with_disk(vec![partition(1, drives::Filesystem::Missing)]);
        let swap = partition(1, drives::Filesystem::Missing);
        for can_change in [drives::Block::can_mount, drives::Block::can_unmount] {
            let targets = tui.targets(&swap, can_change);
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].dev, "/dev/mmtui_test1");
        }
    }

    fn ignored(block: drives::Block) -> drives::Block {
        drives::Block {
            ignored: true,
            ..block
        }
    }

    // The cursor starts on the first row, and `m`, `u` and `e` act on it.
    // It must not start on a device that the user does not see.
    #[test]
    fn ignored_device_has_no_row_and_no_cursor() {
        let mut tui = Tui::default();
        let swap = ignored(udisks_block("/dev/mmtui_swap", None));
        show(&mut tui, vec![swap, udisks_block("/dev/mmtui_data", None)]);
        assert_eq!(selected(&tui).dev, "/dev/mmtui_data");
        let screen = draw(&mut tui);
        assert!(screen.contains("/dev/mmtui_data"), "{screen}");
        assert!(!screen.contains("/dev/mmtui_swap"), "{screen}");
    }

    // The user ignores a partition because it is not interesting, so `m` on the disk must not mount it.
    #[test]
    fn mount_of_disk_leaves_ignored_partitions() {
        let mut tui = tui_with_disk(vec![ignored(locked_partition(1))]);
        press(&mut tui, KeyCode::Char('m'));
        assert!(tui.passphrase_prompt.is_none());
        assert_eq!(
            tui.last_status,
            "Error: nothing to mount on /dev/mmtui_test"
        );
    }

    // After `u` on a disk the user pulls the stick. A hidden partition that is still mounted loses data.
    #[tokio::test]
    async fn unmount_of_disk_includes_ignored_partitions() {
        let mounted = partition(1, drives::Filesystem::Mounted);
        let mut tui = tui_with_disk(vec![ignored(mounted)]);
        press(&mut tui, KeyCode::Char('u'));
        assert_eq!(tui.last_status, "Unmounting...");
        assert!(tui.operation.is_some());
    }

    // The type of the root filesystem can be in the ignore list. This must not remove the protection of its disk.
    #[test]
    fn unmount_of_disk_with_ignored_root_filesystem_does_nothing() {
        let boot = partition(1, drives::Filesystem::Mounted);
        let root = drives::Block {
            holds_root: true,
            ..partition(2, drives::Filesystem::Mounted)
        };
        let mut tui = tui_with_disk(vec![boot, ignored(root)]);
        press(&mut tui, KeyCode::Char('u'));
        assert!(tui.operation.is_none());
        assert_eq!(
            tui.last_status,
            "Error: /dev/mmtui_test has the root filesystem"
        );
    }

    // Each LUKS partition can have its own passphrase, and a passphrase must go only to its own partition.
    // The mount starts after the last prompt, because a second operation would hide the errors of the first.
    #[tokio::test]
    async fn mount_of_disk_asks_for_all_passphrases_before_it_starts() {
        let mut tui = tui_with_disk(vec![
            partition(1, drives::Filesystem::NotMounted),
            locked_partition(2),
            locked_partition(3),
        ]);
        press(&mut tui, KeyCode::Char('m'));
        enter_passphrase(&mut tui, "/dev/mmtui_test2", "first");

        let prompt = tui.passphrase_prompt.as_ref().expect("no second prompt");
        let other_mounts: Vec<(&str, Option<&str>)> = prompt
            .other_mounts
            .iter()
            .map(|mount| (mount.block.dev.as_str(), mount.passphrase.as_deref()))
            .collect();
        assert_eq!(
            other_mounts,
            [
                ("/dev/mmtui_test1", None),
                ("/dev/mmtui_test2", Some("first"))
            ]
        );

        enter_passphrase(&mut tui, "/dev/mmtui_test3", "second");
        assert!(tui.passphrase_prompt.is_none());
        assert!(tui.operation.is_some());
        assert_eq!(tui.last_status, "Unlocking...");
    }

    // Esc means that the user does not want the operation. A disk that is mounted in part is a surprise,
    // also when the user already gave a passphrase for another partition.
    #[tokio::test]
    async fn escape_in_any_prompt_cancels_mount_of_full_disk() {
        let mut tui = tui_with_disk(vec![
            partition(1, drives::Filesystem::NotMounted),
            locked_partition(2),
            locked_partition(3),
        ]);
        press(&mut tui, KeyCode::Char('m'));
        enter_passphrase(&mut tui, "/dev/mmtui_test2", "first");
        press(&mut tui, KeyCode::Esc);
        assert!(tui.passphrase_prompt.is_none());
        assert!(tui.operation.is_none());
        assert_eq!(tui.last_status, "");
    }

    // One key press on the system disk must not unmount /boot. The root filesystem can be on LVM,
    // and then its partition has no filesystem that udisks can unmount.
    // The user can still unmount /boot on its own row.
    #[tokio::test]
    async fn unmount_of_disk_with_root_filesystem_does_nothing() {
        let boot = partition(1, drives::Filesystem::Mounted);
        let root = drives::Block {
            holds_root: true,
            ..partition(2, drives::Filesystem::Missing)
        };
        let mut tui = tui_with_disk(vec![boot, root]);
        press(&mut tui, KeyCode::Char('u'));
        assert!(tui.operation.is_none());
        assert_eq!(
            tui.last_status,
            "Error: /dev/mmtui_test has the root filesystem"
        );

        press(&mut tui, KeyCode::Down);
        draw(&mut tui);
        press(&mut tui, KeyCode::Char('u'));
        assert!(tui.operation.is_some());
    }

    // "Ok" for an operation that did nothing tells the user that the disk is mounted, but it is not.
    #[tokio::test]
    async fn keys_on_disk_with_nothing_to_do_show_why() {
        let mut tui = tui_with_disk(vec![partition(1, drives::Filesystem::Missing)]);
        for (key, action) in [('m', "mount"), ('u', "unmount")] {
            press(&mut tui, KeyCode::Char(key));
            assert!(tui.operation.is_none());
            assert_eq!(
                tui.last_status,
                format!("Error: nothing to {action} on /dev/mmtui_test")
            );
        }
    }

    fn tui_with_drive(removal: Option<drives::Removal>, partitions: Vec<drives::Block>) -> Tui {
        let mut tui = tui_with_disk(partitions);
        tui.drv[0].object_path = "/stick".to_owned();
        tui.drv[0].removal = removal;
        for block in &mut tui.drv[0].blocks {
            block.drive_path = "/stick".to_owned();
        }
        let of_other_drive = drives::Block {
            drive_path: "/other".to_owned(),
            ..partition(9, drives::Filesystem::Mounted)
        };
        let other_drive = drives::Drive {
            object_path: "/other".to_owned(),
            ..drive(vec![of_other_drive])
        };
        tui.drv.insert(0, other_drive);
        draw(&mut tui);
        tui
    }

    const CD_KEYS: [KeyCode; 4] = [
        KeyCode::Char('l'),
        KeyCode::Char('o'),
        KeyCode::Right,
        KeyCode::Enter,
    ];

    fn tui_with_partition(partition: drives::Block) -> Tui {
        let mut tui = tui_with_disk(vec![partition]);
        press(&mut tui, KeyCode::Down);
        draw(&mut tui);
        assert_eq!(selected(&tui).dev, "/dev/mmtui_test1");
        tui
    }

    // The user mounts a stick to go into it, so one key does both. `m` must still stay in mmtui.
    #[tokio::test]
    async fn cd_key_mounts_device_and_then_changes_directory() {
        let keys = CD_KEYS.map(|key| (key, true));
        for (key, change_directory) in keys.into_iter().chain([(KeyCode::Char('m'), false)]) {
            let mut tui = tui_with_partition(partition(1, drives::Filesystem::NotMounted));
            let result = press(&mut tui, key);
            assert!(matches!(result, InputResult::None), "{key}");
            assert_eq!(tui.last_status, "Mounting...", "{key}");
            let operation = tui.operation.expect("no mount");
            assert_eq!(operation.change_directory, change_directory, "{key}");
        }
    }

    // The passphrase prompt is between the key and the mount. It must not lose the wish of the user.
    #[tokio::test]
    async fn cd_key_on_locked_device_asks_for_passphrase_first() {
        for (key, change_directory) in [('l', true), ('m', false)] {
            let mut tui = tui_with_partition(locked_partition(1));
            press(&mut tui, KeyCode::Char(key));
            enter_passphrase(&mut tui, "/dev/mmtui_test1", "secret");
            assert_eq!(tui.last_status, "Unlocking...");
            let operation = tui.operation.expect("no unlock");
            assert_eq!(operation.change_directory, change_directory, "{key}");
        }

        let mut tui = tui_with_partition(locked_partition(1));
        press(&mut tui, KeyCode::Char('l'));
        press(&mut tui, KeyCode::Esc);
        assert!(tui.passphrase_prompt.is_none());
        assert!(tui.operation.is_none());
    }

    // A disk can have more than one partition, and swap has no directory. The user must see why nothing happens.
    #[test]
    fn cd_key_on_row_without_filesystem_shows_why() {
        let mountable = || partition(1, drives::Filesystem::NotMounted);
        let swap = || partition(1, drives::Filesystem::Missing);
        for key in CD_KEYS {
            for mut tui in [tui_with_disk(vec![mountable()]), tui_with_partition(swap())] {
                assert!(matches!(press(&mut tui, key), InputResult::None));
                assert!(tui.operation.is_none());
                assert_eq!(tui.last_status, "Error: not mounted");
            }
        }
    }

    // A second operation would replace the first, and the user could miss its error. The progress must stay too.
    // udisks can hang, so `q` must quit, and it must not change the directory.
    #[tokio::test]
    async fn cd_key_waits_for_running_operation_but_quit_works() {
        let mut tui = tui_with_partition(partition(1, drives::Filesystem::NotMounted));
        tui.start(
            "Unmounting...",
            std::future::pending::<udisks2::Result<()>>(),
        );
        press(&mut tui, KeyCode::Char('l'));
        assert_eq!(tui.last_status, "Unmounting...");
        let operation = tui.operation.as_ref().expect("operation is lost");
        assert!(!operation.change_directory);

        let mut tui = tui_with_partition(partition(1, drives::Filesystem::NotMounted));
        press(&mut tui, KeyCode::Char('l'));
        let result = press(&mut tui, KeyCode::Char('q'));
        assert!(matches!(result, InputResult::Quit));
    }

    // Only a good mount for `l` may quit. After an error the user must see it, and after `m` the user stays.
    #[tokio::test]
    async fn only_good_mount_for_cd_quits_to_its_path() {
        let path = || Ok(Some("/run/media/user/data".to_owned()));
        let cases = [
            (true, path(), Some("/run/media/user/data"), "Mounting..."),
            (false, path(), None, "Ok"),
            (
                true,
                Err(failure("bad disk", Vec::new())),
                None,
                "Error: bad disk",
            ),
        ];
        for (change_directory, mount, expected_path, expected_status) in cases {
            let mut tui = Tui::default();
            tui.start_mount("Mounting...", change_directory, std::future::ready(mount));
            assert!(matches!(tui.finish_operation().await, InputResult::None));
            tokio::task::yield_now().await;
            let path = match tui.finish_operation().await {
                InputResult::QuitChangeDirectory(path) => Some(path),
                _ => None,
            };
            assert_eq!(path.as_deref(), expected_path);
            assert_eq!(tui.last_status, expected_status);
            assert!(tui.operation.is_none());
            assert!(tui.passphrase_prompt.is_none());
        }
    }

    fn failure(message: &str, locked: Vec<drives::Block>) -> Failure {
        Failure {
            message: message.to_owned(),
            locked,
        }
    }

    async fn tui_after_failed_unlock(locked: Vec<drives::Block>, change_directory: bool) -> Tui {
        let mut tui = Tui::default();
        let result = Err(failure("Error unlocking: Incorrect passphrase.", locked));
        tui.start_mount("Unlocking...", change_directory, std::future::ready(result));
        tokio::task::yield_now().await;
        tui.finish_operation().await;
        tui
    }

    // A typing error in a passphrase is frequent. The user must see it and must be able to type again at once,
    // for the same device and with the same wish: `l` changes the directory and `m` does not.
    #[tokio::test]
    async fn failed_unlock_opens_prompt_again() {
        for change_directory in [true, false] {
            let mut tui =
                tui_after_failed_unlock(vec![locked_partition(1)], change_directory).await;
            assert_eq!(tui.last_status, "Error unlocking: Incorrect passphrase.");
            enter_passphrase(&mut tui, "/dev/mmtui_test1", "secret");
            assert_eq!(tui.last_status, "Unlocking...");
            let operation = tui.operation.expect("no unlock");
            assert_eq!(operation.change_directory, change_directory);
        }
    }

    // On a full disk each partition that failed needs its own passphrase again.
    // The user must be able to stop, also when the passphrase is lost.
    #[tokio::test]
    async fn each_failed_partition_asks_again_until_escape() {
        let locked = || vec![locked_partition(1), locked_partition(2)];
        let mut tui = tui_after_failed_unlock(locked(), false).await;
        enter_passphrase(&mut tui, "/dev/mmtui_test1", "first");
        enter_passphrase(&mut tui, "/dev/mmtui_test2", "second");
        assert!(tui.operation.is_some());

        let mut tui = tui_after_failed_unlock(locked(), false).await;
        press(&mut tui, KeyCode::Esc);
        assert!(tui.passphrase_prompt.is_none());
        assert!(tui.operation.is_none());
        assert_eq!(tui.last_status, "");
    }

    // A partition that is mounted now must not ask again. A partition that is open, but with
    // a damaged filesystem, must not ask too, because its passphrase was correct.
    #[tokio::test]
    async fn only_failed_unlocks_need_a_new_passphrase() {
        let error = |unlock_failed| drives::Error {
            cause: udisks2::Error::Failed,
            text: None,
            unlock_failed,
        };
        let operations = (1..)
            .zip([
                Ok(()),
                Err(error(true)),
                Err(error(false)),
                Err(error(true)),
            ])
            .map(|(number, result)| (locked_partition(number), std::future::ready(result)))
            .collect();
        let failure = run_in_order("/dev/mmtui_test", operations)
            .await
            .unwrap_err();
        let locked: Vec<&str> = failure.locked.iter().map(|b| b.dev.as_str()).collect();
        assert_eq!(locked, ["/dev/mmtui_test2", "/dev/mmtui_test4"]);
    }

    // The user pulls the full stick, not one partition. So each row of the stick must give the same result:
    // all of its mounted and open partitions, also those that the table hides, and nothing of other drives.
    #[test]
    fn eject_of_any_row_is_for_all_mounted_partitions_of_its_drive() {
        use drives::Filesystem::{Missing, Mounted, NotMounted};
        let open_luks = drives::Block {
            encryption: drives::Encryption::Unlocked(drives::Cleartext {
                object_path: "/cleartext".to_owned(),
                devices: Vec::new(),
            }),
            ..partition(4, NotMounted)
        };
        let tui = tui_with_drive(
            Some(drives::Removal::PowerOff),
            vec![
                partition(1, Mounted),
                partition(2, NotMounted),
                ignored(partition(3, Mounted)),
                open_luks,
                partition(5, Missing),
                locked_partition(6),
            ],
        );
        for row in &tui.drv[1].blocks {
            let ejection = tui.ejection(row).expect("refused");
            assert_eq!(ejection.drive_path, "/stick");
            assert_eq!(ejection.removal, drives::Removal::PowerOff);
            let mounted: Vec<&str> = ejection.mounted.iter().map(|b| b.dev.as_str()).collect();
            assert_eq!(
                mounted,
                ["/dev/mmtui_test1", "/dev/mmtui_test3", "/dev/mmtui_test4"]
            );
        }
    }

    #[tokio::test]
    async fn eject_key_starts_when_drive_supports_it() {
        for removal in [drives::Removal::PowerOff, drives::Removal::Eject] {
            let mut tui = tui_with_drive(Some(removal), Vec::new());
            press(&mut tui, KeyCode::Char('e'));
            assert!(tui.operation.is_some());
            assert_eq!(tui.last_status, "Ejecting...");
        }
    }

    // udisks refuses an internal disk only after the unmount, and then /home or /boot is gone for nothing.
    #[test]
    fn eject_of_drive_without_support_unmounts_nothing() {
        let mounted = partition(1, drives::Filesystem::Mounted);
        let mut tui = tui_with_drive(None, vec![mounted]);
        press(&mut tui, KeyCode::Char('e'));
        assert!(tui.operation.is_none());
        assert_eq!(tui.last_status, "Error: /dev/mmtui_test cannot be ejected");
    }

    // A system can run from a USB stick, which supports PowerOff.
    // The root can be in a hidden partition, and the unmount of /boot before the error also does damage.
    #[test]
    fn eject_of_drive_with_root_filesystem_unmounts_nothing() {
        let boot = partition(1, drives::Filesystem::Mounted);
        let root = ignored(drives::Block {
            holds_root: true,
            ..partition(2, drives::Filesystem::Missing)
        });
        let mut tui = tui_with_drive(Some(drives::Removal::PowerOff), vec![boot, root]);
        for dev in ["/dev/mmtui_test", "/dev/mmtui_test1"] {
            assert_eq!(selected(&tui).dev, dev);
            press(&mut tui, KeyCode::Char('e'));
            assert!(tui.operation.is_none());
            assert_eq!(
                tui.last_status,
                format!("Error: the drive of {dev} has the root filesystem")
            );
            press(&mut tui, KeyCode::Down);
            draw(&mut tui);
        }
    }

    // A drive without power loses the data that a busy partition did not write.
    // The drive must stay on, and the user must see which partition is the problem.
    #[tokio::test]
    async fn drive_is_removed_only_after_all_unmounts() {
        use udisks2::Error::{Failed, NotAuthorized};
        let result = |unmounts: [udisks2::Result<()>; 2], removal: udisks2::Result<()>| async {
            let mut is_removed = false;
            let unmounts = (1..)
                .zip(unmounts)
                .map(|(number, result)| {
                    let block = partition(number, drives::Filesystem::Mounted);
                    (
                        block,
                        std::future::ready(result.map_err(drives::Error::from)),
                    )
                })
                .collect();
            let removal = async {
                is_removed = true;
                removal.map_err(drives::Error::from)
            };
            let result = unmount_and_remove("/dev/mmtui_test", unmounts, removal).await;
            (result, is_removed)
        };
        assert_eq!(result([Ok(()), Ok(())], Ok(())).await, (Ok(()), true));
        assert_eq!(
            result([Err(Failed), Ok(())], Ok(())).await,
            (Err(format!("/dev/mmtui_test1: {Failed}")), false)
        );
        assert_eq!(
            result([Ok(()), Ok(())], Err(NotAuthorized)).await,
            (Err(NotAuthorized.to_string()), true)
        );
    }

    // One bad partition must not stop the others, and the user must see each error with its device.
    // The selected row already tells the device, so its error stays short.
    #[tokio::test]
    async fn failed_partition_does_not_stop_the_others() {
        use udisks2::Error::{Failed, NotAuthorized};
        let block = |number| partition(number, drives::Filesystem::NotMounted);
        let operations = |results: [udisks2::Result<()>; 3]| {
            (1..)
                .zip(results)
                .map(|(number, result)| {
                    (
                        block(number),
                        std::future::ready(result.map_err(drives::Error::from)),
                    )
                })
                .collect::<Vec<_>>()
        };
        let run = async |selected_dev, operations| {
            let result = run_in_order(selected_dev, operations).await;
            result.map_err(|failure| failure.message)
        };
        let results = [Err(Failed), Ok(()), Err(NotAuthorized)];
        assert_eq!(
            run("/dev/mmtui_test", operations(results)).await,
            Err(format!(
                "/dev/mmtui_test1: {Failed}; /dev/mmtui_test3: {NotAuthorized}"
            ))
        );
        assert_eq!(
            run("/dev/mmtui_test", operations([Ok(()), Ok(()), Ok(())])).await,
            Ok(vec![(), (), ()])
        );
        let selected_partition = vec![(block(1), std::future::ready(Err::<(), _>(Failed.into())))];
        assert_eq!(
            run("/dev/mmtui_test1", selected_partition).await,
            Err(Failed.to_string())
        );
    }
}

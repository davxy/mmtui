mod busy;
mod config;
mod drives;
mod mountpoints;
mod space;
mod tui;

use crate::{config::Config, space::SpaceReader};
use crossterm::{
    event::{Event, EventStream, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{prelude::CrosstermBackend, Terminal};
use std::{io::stderr, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tui::{InputResult, Tui};

#[tokio::main]
async fn main() -> udisks2::Result<()> {
    let config = Config::load_or_default();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // tokio catches a panic in a task, and mmtui keeps running.
        if std::thread::current().name() == Some("main") {
            let _ = disable_raw_mode();
            let _ = execute!(stderr(), LeaveAlternateScreen);
        }
        default_hook(info);
    }));
    enable_raw_mode().unwrap();
    execute!(stderr(), EnterAlternateScreen).unwrap();
    let mut terminal = Terminal::new(CrosstermBackend::new(stderr())).unwrap();

    let period = Duration::from_secs_f32(1.0 / 10.0);
    let mut interval = tokio::time::interval(period);
    let mut events = EventStream::new();

    let state: Arc<Mutex<Result<Vec<drives::Drive>, String>>> =
        Arc::new(Mutex::new(Ok(Vec::new())));
    let s = state.clone();
    tokio::spawn(async move {
        let mut space_reader = SpaceReader::default();
        loop {
            let scan = drives::collect_all(&config, &mut space_reader).await;
            *s.lock().await = scan.map_err(|error| format!("udisks: {error}"));
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let mut output_change_path = String::new();
    let mut tui = Tui::default();
    loop {
        tui.update(&*state.lock().await);
        if let InputResult::QuitChangeDirectory(path) = tui.finish_operation().await {
            output_change_path = path;
            break;
        }
        terminal
            .draw(|f| tui.draw(f))
            .expect("failed to draw frame");

        let key = tokio::select! {
            _ = interval.tick() => continue,
            Some(Ok(Event::Key(key))) = events.next() => key,
        };

        if key.kind == KeyEventKind::Press {
            match tui.input(key) {
                InputResult::None => {}
                InputResult::Quit => break,
                InputResult::QuitChangeDirectory(p) => {
                    output_change_path = p;
                    break;
                }
            }
        }
    }

    disable_raw_mode().unwrap();
    execute!(stderr(), LeaveAlternateScreen).unwrap();
    println!("{output_change_path}");
    Ok(())
}

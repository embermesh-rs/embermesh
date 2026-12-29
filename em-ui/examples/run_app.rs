//! Runs an app from its folder in the simulator and writes what it shows as PNGs.
//! Run: `cargo run -p em-ui --features sim --example run_app -- <app folder> <out dir> [step]...`,
//! for example with `apps/NOTES /tmp/notes click "type Buy milk" enter "shot list"`.
//! What the app saves is in the out dir too, and the next run finds it. A step `+<app folder>` puts
//! another app on the card, which the user has allowed.

use std::path::Path;

use em_ui::app::app_api::SoundCmd;
use em_ui::sim::to_png;
use em_ui::sim_app::card::Card;
use em_ui::sim_app::device::{Play, Step, play_all};

fn main() {
    if let Err(e) = run(std::env::args().skip(1).collect()) {
        eprintln!("run_app: {e}");
        std::process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let [folder, out, steps @ ..] = &args[..] else {
        return Err(format!(
            "run_app <app folder> <out dir> [+<app folder>]... [step]..., with the steps\n{}",
            Step::HELP
        ));
    };
    let (others, steps): (Vec<&String>, Vec<&String>) =
        steps.iter().partition(|s| s.starts_with('+'));
    let steps: Result<Vec<Vec<Step>>, String> = steps.iter().map(|s| Step::parse(s)).collect();
    let out = Path::new(out);
    let failed = |e: std::io::Error| format!("{}: {e}", out.display());
    std::fs::create_dir_all(out).map_err(failed)?;
    let folders = std::iter::once(folder.as_str()).chain(others.iter().map(|s| &s[1..]));
    let cards: Result<Vec<Card>, String> = folders.map(|f| Card::open(Path::new(f), out)).collect();
    let played = play_all(cards?, steps?.concat(), Play::default())?;
    println!("allowed: {:?}", played.perms);
    print!("{}", played.log);
    for (chat, _) in &played.sent {
        println!("a message went to {chat}");
    }
    for (at, sound) in &played.sounds {
        println!("sound at {at} ms: {}", words(sound));
    }
    for (id, end) in &played.before {
        println!("{} ended: {end:?}", id.as_str());
    }
    println!("the end: {:?}; saved {} times", played.end, played.saves);
    for (name, picture) in &played.shots {
        for (at, scale) in [("", 1), ("@3x", 3)] {
            let file = out.join(format!("{name}{at}.png"));
            std::fs::write(file, to_png(picture, scale)).map_err(failed)?;
        }
    }
    println!("wrote {} pictures to {}", played.shots.len(), out.display());
    Ok(())
}

/// What the loudspeaker would do.
fn words(sound: &SoundCmd) -> String {
    let SoundCmd::Play(notes) = sound else {
        return "stop".into();
    };
    let notes: Vec<String> = notes
        .iter()
        .map(|n| match n.hz {
            0 => format!("pause {} ms", n.ms),
            hz => format!("{hz} Hz {} ms", n.ms),
        })
        .collect();
    notes.join(", ")
}

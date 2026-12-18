use std::{fmt, path::Path};

use c64_colors::colors::Color;
use c64_encoder::intro::{Condition, Intro, IntroError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Resource {
    Loading,
    Act1,
    Act2,
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Resource::Loading => write!(f, "loading"),
            Resource::Act1 => write!(f, "act1"),
            Resource::Act2 => write!(f, "act2"),
        }
    }
}

fn build_dev_disk() -> Result<(), IntroError> {
    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .allow_absolute_entry(true)
        .resource(Resource::Loading, "resources/render/loading/")
        .resource(Resource::Act1, "resources/render/001/")
        .resource(Resource::Act2, "resources/render/002/")
        .script(|resources, script| {
            let loading_animation = resources.get(Resource::Loading)?;
            let act1 = resources.get(Resource::Act1)?;
            let act2 = resources.get(Resource::Act2)?;

            script.load(loading_animation);
            script.wait_loaded();
            script.load(act1);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(loading_animation);
            });
            script.load(act2);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(loading_animation);
            });
            // The loading animation keeps the BASIC palette. Switch to the
            // intro palette as a separate script element before Act 1 starts.
            script.set_palette([Color::Black, Color::White, Color::DarkGrey, Color::Grey]);
            script.play(act1);
            script.play(act2);
            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn main() -> Result<(), IntroError> {
    build_dev_disk()
}

use std::path::Path;

use c64_encoder::intro::{Condition, Intro, IntroError};

fn build_dev_disk() -> Result<(), IntroError> {
    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .allow_absolute_entry(true)
        .resource("loading", "resources/render/loading/")
        .resource("act1", "resources/render/001/")
        .resource("act2", "resources/render/002/")
        .script(|resources, script| {
            let loading_animation = resources.resource("loading")?;
            let act1 = resources.resource("act1")?;
            let act2 = resources.resource("act2")?;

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
            script.play(act1);
            script.play(act2);
            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn main() -> Result<(), IntroError> {
    build_dev_disk()
}

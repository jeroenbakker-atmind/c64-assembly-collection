use std::path::Path;

use c64_encoder::intro::{Condition, Intro, IntroError};
use cube_encoder::encode_act_demo;

fn build_dev_disk() -> Result<(), IntroError> {
    let act1 = encode_act_demo(1, 100);
    let act2 = encode_act_demo(2, 100);

    Intro::new("intro_main")
        .drive_ready_refreshes(20)
        // The demo replays a whole act, so the loop back edge enters frame 1
        // from the act's final frame. Neither bridge order is safe there; the
        // absolute entry is the intended fallback.
        .allow_absolute_entry(true)
        .resource("act1", &act1.demo)
        .resource("act2", &act2.demo)
        .script(|resources, script| {
            let act1 = resources.resource("act1")?;
            let act2 = resources.resource("act2")?;

            script.load(act1);
            script.wait_loaded();

            // The next act loads while the previous one replays. The loop always
            // finishes a whole pass before it checks the load result.
            script.load(act2);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(act1);
            });
            script.play(act2);
            Ok(())
        })?
        .write_disk(Path::new("development.D64"), "development", b"FYR", "intro")
}

fn main() -> Result<(), IntroError> {
    build_dev_disk()
}

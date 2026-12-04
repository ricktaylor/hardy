use std::{
    env::current_dir,
    fs::{File, read_dir},
    io::Read as _,
};

use tracing::info;

use crate::send_random;

#[test]
#[ignore = "a post-mortem replay of one artifact: run with `cargo test -- --ignored`"]
fn replays_one_artifact() {
    if let Ok(mut file) = File::open("./artifacts/bpa/oom-da39a3ee5e6b4b0d3255bfef95601890afd80709")
    {
        let mut buffer = Vec::new();
        if file.read_to_end(&mut buffer).is_ok() {
            send_random(&buffer);
        }
    }
}

#[test]
#[ignore = "a post-mortem replay of the corpus: run with `cargo test -- --ignored`"]
fn replays_the_corpus() {
    match read_dir("./corpus/bpa") {
        Err(e) => {
            eprintln!(
                "Failed to open dir: {e}, curr dir: {}",
                current_dir().unwrap().display()
            );
        }
        Ok(dir) => {
            let mut count = 0u64;
            for path in dir.flatten() {
                let path = path.path();
                if path.is_file()
                    && let Ok(mut file) = File::open(&path)
                {
                    let mut buffer = Vec::new();
                    if file.read_to_end(&mut buffer).is_ok() {
                        send_random(&buffer);

                        count = count.saturating_add(1);
                    }
                }
            }
            info!("Processed {count} bundles");
        }
    }
}

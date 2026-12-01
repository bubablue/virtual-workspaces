use std::path::PathBuf;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let source = PathBuf::from(args.next().expect("usage: clone_strategies <source-dir> <scratch-dir>"));
    let scratch = PathBuf::from(args.next().expect("usage: clone_strategies <source-dir> <scratch-dir>"));
    std::fs::create_dir_all(&scratch).unwrap();
    let entries = vws_storage::top_level_entries(&source).unwrap();
    let threads = vws_storage::default_threads();

    let run = |label: &str, work: &dyn Fn(&PathBuf)| {
        let destination = scratch.join(label);
        let started = Instant::now();
        work(&destination);
        let elapsed = started.elapsed();
        let removed = Instant::now();
        std::fs::remove_dir_all(&destination).unwrap();
        println!("{label:<28} clone {:>7.0}ms   remove {:>7.0}ms", elapsed.as_secs_f64() * 1000.0, removed.elapsed().as_secs_f64() * 1000.0);
    };

    run("directory-clonefile", &|d| vws_storage::clone_path(&source, d).unwrap());
    for count in [1, 4, threads] {
        run(&format!("split-{count}-threads"), &|d| {
            std::fs::create_dir(d).unwrap();
            vws_storage::clone_split(&source, d, &entries, count, count * 16).unwrap();
        });
    }
    for count in [1, threads] {
        run(&format!("per-file-{count}-threads"), &|d| {
            vws_storage::clone_tree(&source, d, count).unwrap();
        });
    }
}

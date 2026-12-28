//! Synths made and loaded at the same moment on several threads, as when a project with a few
//! instruments opens. In a process of its own: some of what synths share is only set up once.

use std::path::Path;
use std::sync::Barrier;

use merlin_sfizz::Synth;

/// Without our patches (see build.rs) this corrupts the heap, which aborts the process.
#[test]
fn synths_can_be_made_and_loaded_at_once() {
    const THREADS: usize = 4;
    let start = Barrier::new(THREADS);
    std::thread::scope(|t| {
        for thread in 0..THREADS {
            let start = &start;
            t.spawn(move || {
                for round in 0..50 {
                    // Curves no other instrument has, so that every load adds to the shared ones.
                    let mut text = String::from("<region> sample=*sine eg01_time1=1\n");
                    for i in 0..64 {
                        let shape = (thread * 64 + i) as f32 * 0.01 + round as f32 * 0.001;
                        text += &format!("eg01_shape{}={shape}\n", i + 1);
                    }
                    start.wait();
                    let mut s = Synth::new();
                    assert!(s.load_string(Path::new("/a.sfz"), &text));
                    assert_eq!(s.num_regions(), 1);
                    let (mut l, mut r) = ([0.0; 256], [0.0; 256]);
                    s.note_on(0, 60, 100);
                    s.render(&mut l, &mut r);
                    assert!(l.iter().chain(&r).all(|x| x.is_finite()));
                }
            });
        }
    });
}

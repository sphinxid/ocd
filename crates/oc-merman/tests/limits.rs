use std::time::{Duration, Instant};

use oc_merman::{Rendered, render};

mod common;

/// Diagrams that once overflowed the stack, looped or froze draw, or fail as a syntax error, within seconds.
#[test]
fn hostile_diagrams_end_promptly() {
    let palette = common::corpus_palette(&common::corpus());
    // A release build draws all of these in under a second; an unoptimized one takes about ten times as long.
    let limit = Duration::from_secs(if cfg!(debug_assertions) { 60 } else { 8 });
    // A hundred parallel labeled transitions out of a choice, in a composite state with a note.
    let labels = format!(
        "stateDiagram-v2\n  [*] --> Processing\n  state Processing {{\n    [*] --> Validate\n    Validate --> Decision\n    \
         state Decision <<choice>>\n    Decision --> Accepted: valid\n    Decision --> Rejected: invalid\n    \
         Accepted --> [*]\n    Rejected --> [*]\n  }}\n  note right of Processing\n    Validation and routing happen\n    \
         inside this composite state.\n  end note\n  Processing --> Complete\n  Complete --> [*]\n{}",
        "  Decision --> Rejected: invalid\n".repeat(96)
    );
    for (source, drawn) in [
        // Groups nested in one of their own ID, by way of another group.
        (
            "flowchart LR\n  subgraph Y\n    subgraph X\n      A\n    end\n  end\n  subgraph X\n    subgraph Y\n      B\n    end\n  end",
            false,
        ),
        ("stateDiagram-v2\n  state X {\n    state X {\n      A --> B\n    }\n  }", false),
        // A side route that leaves on the row it arrives on.
        (
            "stateDiagram-v2\n  state Session {\n    state Open {\n      [*] --> Clean\n      Clean --> Dirty: edit\n      \
             Dirty --> Clean: save\n    }\n  }\n  Session --> [*]\n  Clean😀 --> Dirty: edit\n  Clean --> Dirty: edit",
            true,
        ),
        // A Gantt axis whose steps no longer move its dates.
        ("gantt\n  dateFormat x\n  a :t1, 1e300, 1e300", true),
        (&labels, true),
    ] {
        let started = Instant::now();
        let rendered = render(source, 120, &palette);
        let ended =
            if drawn { matches!(rendered, Rendered::Diagram(_)) } else { matches!(rendered, Rendered::Syntax { .. }) };
        assert!(ended, "{source}");
        assert!(started.elapsed() < limit, "{:?}: {source}", started.elapsed());
    }
}

const CROWDED_STATE: &str = "stateDiagram-v2\n  direction TB\n  AcceptingJobs --> Done\n  AcceptingJobs --> AcceptingJobs: waiting for job\n  note right of AcceptingJobs: ";

fn crowded_state(direction: &str) -> String {
    format!("{}{}<br/>1<br/>2<br/>3<br/>4", CROWDED_STATE.replace("direction TB", direction), "x".repeat(500))
}

fn grid_text(grid: &oc_merman::state::drawing::Grid) -> String {
    grid.rows().iter().map(|row| row.iter().map(|cell| cell.ch.as_str()).collect::<String>()).collect::<Vec<_>>().join("\n")
}

/// markdown.test.ts (2.6.4 #71250): a state diagram whose layout fails shows its source instead of closing the
/// TUI, and a horizontal one whose fold fails on resize keeps its horizontal drawing.
#[test]
fn failed_state_layouts_show_the_source() {
    let palette = common::corpus_palette(&common::corpus());
    for suffix in ["", "\n  Done -->"] {
        let source = format!("{}{suffix}", crowded_state("direction TB"));
        let rendered = render(&source, 80, &palette);
        assert!(matches!(rendered, Rendered::Code | Rendered::Syntax { prefix: None, .. }), "{suffix:?}: {rendered:?}");
    }
    let composites = "stateDiagram-v2\n  direction LR\n  state \"left\" as left {\n    done --> [*]\n  }\n  \
                      state \"right\" as right {\n    [*] --> pending\n    failed --> [*]\n  }";
    assert_eq!(render(composites, 80, &palette), Rendered::Code);

    let source = oc_merman::state::parser::parse(&crowded_state("direction LR")).unwrap();
    let wide = oc_merman::state::drawing::draw(&source, Some(600)).unwrap();
    assert!(grid_text(&wide).contains("waiting for job"));
    let narrow = oc_merman::state::drawing::draw(&source, Some(80)).unwrap();
    assert!(grid_text(&narrow).contains("AcceptingJobs"));
    assert_eq!(grid_text(&narrow), grid_text(&wide));
}

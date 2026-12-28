//! Draws the comparison of the arms as one picture for a README, light or dark as the system of
//! the reader is

use crate::claude::Arm;
use crate::report::Group;

const STYLE: &str = r#"
    text { font: 13px system-ui, -apple-system, "Segoe UI", sans-serif; fill: #191919 }
    .title { font-size: 18px; font-weight: 600 }
    .change { font-size: 20px; font-weight: 600 }
    .soft { fill: #666666 }
    .surface { fill: #ffffff }
    .line { stroke: #e7e7e7 }
    .axis { stroke: #c2c2c2 }
    .baseline { fill: #949494 }
    .lsp { fill: #257de0 }
    @media (prefers-color-scheme: dark) {
      text { fill: #efefef }
      .soft { fill: #9c9c9c }
      .surface { fill: #191919 }
      .line { stroke: #303030 }
      .axis { stroke: #474747 }
      .baseline { fill: #6e6e6e }
      .lsp { fill: #338ced }
    }"#;

const TITLE: &str = "Elm refactoring in Claude Code";

const WIDTH: usize = 780;
const HEIGHT: usize = TOP + 4 * ROW + 8;
/// Where the first row begins, and how high each of them is
const TOP: usize = 108;
const ROW: usize = 68;
/// Where the bars begin, how long the longest one is, and where the changes stand
const BARS: usize = 170;
const LONGEST: f64 = 300.0;
const CHANGES: usize = 560;

fn line(class: &str, [x1, x2]: [usize; 2], [y1, y2]: [usize; 2]) -> String {
    format!("  <line class=\"{class}\" x1=\"{x1}\" x2=\"{x2}\" y1=\"{y1}\" y2=\"{y2}\"/>\n")
}

fn text(x: usize, y: usize, class: &str, text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    format!("  <text x=\"{x}\" y=\"{y}\" class=\"{class}\">{text}</text>\n")
}

/// A bar from the axis on, with round corners at its end
fn bar(y: usize, length: f64, class: &str) -> String {
    let (straight, round) = ((length - 4.0).max(0.0), length.min(4.0));
    let corners = format!("q{round:.1},0 {round:.1},4v10q0,4 -{round:.1},4");
    format!(
        "  <path class=\"{class}\" d=\"M{BARS},{y}h{straight:.1}{corners}h-{straight:.1}z\"/>\n"
    )
}

/// A figure of both arms, each a share of the longest bar, with what the server changed
fn row(at: usize, name: &str, shares: [f64; 2], said: [String; 2], change: [&str; 2]) -> String {
    let (top, middle) = (TOP + at * ROW, TOP + at * ROW + ROW / 2);
    let mut drawn = line("line", [24, WIDTH - 24], [top, top]) + &text(24, middle + 5, "", name);
    for (at, arm) in Arm::ALL.into_iter().enumerate() {
        let (y, length) = (middle - 19 + 20 * at, LONGEST * shares[at]);
        drawn += &bar(y, length, arm.name());
        drawn += &text(BARS + length as usize + 8, y + 14, "", &said[at]);
    }
    drawn += &line("axis", [BARS, BARS], [middle - 23, middle + 23]);
    // A minus is as wide as a plus
    let [change, detail] = change.map(|text| text.replace('-', "\u{2212}"));
    drawn + &text(CHANGES, middle, "change", &change) + &text(CHANGES, middle + 19, "soft", &detail)
}

/// The picture of a comparison
pub fn drawn(group: &Group, model: &str) -> String {
    let (tasks, pairs, [less, more]) = (group.tasks, group.pairs, group.solved_more);
    let size = format!("width=\"{WIDTH}\" height=\"{HEIGHT}\"");
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {WIDTH} {HEIGHT}\" {size} role=\"img\">\n  \
         <title>{TITLE}</title>\n  <style>{STYLE}\n  </style>\n  <rect class=\"surface\" {size}/>\n"
    );
    let about = format!("{tasks} tasks, {pairs} pairs of sessions, {model}");
    svg += &(text(24, 34, "title", TITLE) + &text(24, 56, "soft", &about));
    let names = ["without elm-lsp-rust", "with elm-lsp-rust"];
    for (at, name) in names.iter().enumerate() {
        let (x, class) = (24 + 170 * at, Arm::ALL[at].name());
        let place = format!("x=\"{x}\" y=\"76\" width=\"12\" height=\"12\" rx=\"3\"");
        svg += &format!("  <rect class=\"{class}\" {place}/>\n");
        svg += &text(x + 18, 87, "", name);
    }
    let shares = group.solved.map(|solved| solved as f64 / pairs as f64);
    let points = format!("{:+.0} points", 100.0 * (shares[1] - shares[0]));
    let split = format!("better in {more} tasks, worse in {less}");
    let said = group.solved.map(|solved| format!("{solved} of {pairs}"));
    svg += &row(0, "Solved", shares, said, [&points, &split]);
    let names = [
        ("Cost of a session", "$", ""),
        ("Time of a session", "", " s"),
        ("Edits by hand", "", ""),
    ];
    for (at, (it, (name, before, after))) in group.measures.iter().zip(names).enumerate() {
        let most = it.means[0].max(it.means[1]).max(f64::MIN_POSITIVE);
        let shares = it.means.map(|mean| mean / most);
        let said = it.shown().map(|mean| format!("{before}{mean}{after}"));
        let change = [&*it.change(), &*it.certainty()];
        svg += &row(at + 1, name, shares, said, change);
    }
    svg + "</svg>\n"
}

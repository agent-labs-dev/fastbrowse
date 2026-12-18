mod common;
mod dispatch_support;

use common::{eval_active, harness};
use dispatch_support::action;
use fastbrowse_core::models::{Operation, StepOutcome};
use fastbrowse_core::page::Page;

/// A switch drawn on a canvas, its state only in the pixels: no control or text changes when it is pressed, so only a
/// picture of its box can tell the run the press turned it (#1811).
const SWITCH: &str = r#"document.body.innerHTML = '<p>Alerts <canvas id=s width=96 height=48></canvas></p><p>Other</p>';
const c = document.getElementById('s'), g = c.getContext('2d'); let on = false;
const draw = () => { g.clearRect(0, 0, 96, 48); g.fillStyle = on ? '#2e7d32' : '#9e9e9e'; g.fillRect(4, 8, 88, 32);
  g.fillStyle = '#fff'; g.fillRect(on ? 52 : 8, 12, 36, 24); };
c.addEventListener('click', () => { on = !on; draw(); }); draw(); true"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_a_drawn_switch_is_pictured_changed_by_a_press_and_alike_without_one() {
    let h = harness().await.expect("Chrome required for drawn control pictures");
    h.page.navigate("data:text/html,<body>Loading", None).await.unwrap();
    eval_active(&h.session, SWITCH).await;
    let obs = h.observe().await;
    let switch = obs.controls.iter().find(|c| c.drawn == Some(true)).expect("the canvas is a drawn control");
    let before = Page::drawing(&h.page, &switch.id).await.unwrap().expect("a picture of the canvas");
    let again = Page::drawing(&h.page, &switch.id).await.unwrap().expect("a second picture");
    assert_eq!(before, again, "a drawing nothing touched pictures the same, byte for byte");
    let pressed = h.page.act(&action(Operation::Click, switch), &obs).await.unwrap();
    assert_eq!(pressed.outcome, StepOutcome::Executed, "{pressed:?}");
    let after = Page::drawing(&h.page, &switch.id).await.unwrap().expect("a picture after the press");
    h.close().await;
    assert_ne!(before, after, "the press repainted the switch");
}

//! How long programs waited for a resource: a row among the facts of the CPU,
//! memory and disk pages, left out where the system does not count it.
use super::*;
use argus_core::system::Stall;

/// What the row's tip says: what is counted, and the share of time in which
/// every active program waited.
fn hint(resource: &str, stall: Option<Stall>) -> String {
    let counted = label(&format!("performance.pressure.{resource}Hint"));
    match stall.and_then(|stall| stall.full) {
        Some(full) => format!(
            "{counted}\n{}",
            tr!("performance.pressure.full", value = share(full))
        ),
        None => counted,
    }
}

fn share(value: f32) -> String {
    format!("{}%", theme::cpu(f64::from(value)))
}

/// `resource` is the key in `performance.pressure`.
pub(super) fn pressure_row(resource: &'static str, stall: Option<Stall>) -> (String, AnyElement) {
    let hint = hint(resource, stall);
    (
        label(&format!("performance.pressure.{resource}")),
        div()
            .id(SharedString::from(format!("pressure-{resource}")))
            .child(stall.map_or_else(missing, |stall| share(stall.some)))
            .tooltip(move |window, cx| widgets::tooltip(hint.clone(), window, cx))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::{Stall, hint};

    #[test]
    fn the_tip_adds_the_time_everything_waited_where_it_is_counted() {
        let stall = |full| Some(Stall { some: 12., full });
        let plain = hint("cpu", stall(None));
        assert_eq!(plain, hint("cpu", None));
        assert!(!plain.contains('\n'));
        let both = hint("memory", stall(Some(3.)));
        assert_eq!(both.lines().count(), 2);
        assert!(both.ends_with('%') && both.contains('3'));
    }
}

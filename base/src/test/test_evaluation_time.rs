#![allow(clippy::unwrap_used)]

//! An evaluation with a time limit: what is done in time keeps its value, what
//! is not is `#CALC!`, "not calculated in time", and an evaluation of the
//! changes runs it again when its formula or what it reads is written.

use std::time::Duration;

use crate::cell::CellValue;
use crate::cf_types::{
    CfRuleInput, Cfvo, ColorScaleThreshold, Icon, IconThreshold, PeriodType, TextOperator,
    ValueOperator,
};
use crate::test::util::new_empty_model;
use crate::types::Color;
use crate::Model;

/// A formula in B1 done at once, a long SUM in B2, a formula after it in B3
/// that reads B1, and in D what reads them. The clock is looked at every
/// 1,024 nodes and cells, and every 64 rows of a range, so with no time at all
/// B1 is done before the first look, B2 is not.
fn model<'a>() -> Model<'a> {
    let mut model = new_empty_model();
    for row in 1..=100_000 {
        model._set(&format!("E{row}"), "1");
    }
    model._set("B1", "=1+1");
    model._set("B2", "=SUM(E1:E100000)");
    model._set("B3", "=B1*3");
    model._set("D10", "=B2+1");
    model._set("D11", "=NOW()>0");
    model._set("D12", "=IFERROR(B3,0)+Z5");
    model._set("D13", "=COUNT(B3)");
    model
}

fn late(model: &Model) -> Vec<String> {
    model
        .late_cells()
        .iter()
        .map(|cell| format!("{}{}", (b'A' + cell.column as u8 - 1) as char, cell.row))
        .collect()
}

/// Evaluated with no time at all, then the limit taken off.
fn cut<'a>() -> Model<'a> {
    let mut model = model();
    model.set_evaluation_time_limit(Some(Duration::ZERO));
    model.evaluate();
    model.set_evaluation_time_limit(None);
    model
}

#[test]
fn what_is_not_done_in_time_is_an_error_and_the_rest_keeps_its_value() {
    let model = cut();
    assert_eq!(model._get_text("B1"), "2");
    for cell in ["B2", "B3", "D10", "D11", "D12", "D13"] {
        assert_eq!(model._get_text(cell), "#CALC!", "{cell}");
    }
    assert_eq!(late(&model), ["B2", "B3", "D10", "D11", "D12", "D13"]);
    let cell = model
        .workbook
        .worksheet(0)
        .unwrap()
        .cell(2, 2)
        .unwrap()
        .into_owned();
    assert!(
        format!("{cell:?}").contains(crate::evaluation::NOT_IN_TIME),
        "{cell:?}"
    );
}

#[test]
fn a_late_formula_runs_again_when_what_it_reads_changes_and_not_otherwise() {
    let mut model = cut();
    // a change of nothing they read runs none of them, the volatile one included
    model._set("Z1", "5");
    model.evaluate_changes();
    assert_eq!(late(&model), ["B2", "B3", "D10", "D11", "D12", "D13"]);
    // B3 reads B1, which it never got to read
    model._set("B1", "=1+2");
    model.evaluate_changes();
    assert_eq!(model._get_text("B3"), "9");
    // B2 reads E1, and D10 reads B2, which it never got to read either
    model._set("E1", "2");
    model.evaluate_changes();
    assert_eq!(model._get_text("B2"), "100001");
    assert_eq!(model._get_text("D10"), "100002");
    // B3 changed, so D12 and D13 ran again: their values are known now
    assert_eq!(model._get_text("D12"), "9");
    assert_eq!(model._get_text("D13"), "1");
    assert_eq!(late(&model), ["D11"]);
}

#[test]
fn what_reads_a_late_formula_is_late_whatever_it_makes_of_the_error() {
    let mut model = cut();
    // D12 runs again for Z5, and B3 is still late: IFERROR does not make 5 of it
    model._set("Z5", "5");
    model.evaluate_changes();
    assert_eq!(model._get_text("D12"), "#CALC!");
    assert!(late(&model).contains(&"D12".to_string()));
    // a late formula written over is late no longer
    model._set("B3", "5");
    model.evaluate_changes();
    assert!(!late(&model).contains(&"B3".to_string()));
    assert_eq!(model._get_text("D12"), "10");
}

#[test]
fn a_full_evaluation_runs_the_late_formulas_again() {
    let mut model = cut();
    model.evaluate();
    assert_eq!(model._get_text("B2"), "100000");
    assert_eq!(model._get_text("B3"), "6");
    assert!(late(&model).is_empty());
}

#[test]
fn the_conditional_formats_read_the_values_that_came_in_time() {
    let mut model = model();
    model
        .add_conditional_formatting(
            0,
            "B1",
            CfRuleInput::Formula {
                formula: "=$B$1>1".to_string(),
                format: super::conditional_formatting::red_fill(),
                stop_if_true: false,
            },
        )
        .unwrap();
    model.set_evaluation_time_limit(Some(Duration::ZERO));
    model.evaluate();
    assert_eq!(model._get_text("B2"), "#CALC!");
    let style = model.get_extended_style_for_cell(0, 1, 2).unwrap();
    assert_eq!(style.style.fill.color, Color::Rgb("#FF0000".to_string()));
}

/// Conditional formats of each kind over 300 rows of numbers, texts, dates,
/// errors and empty cells, evaluated with `limit`.
fn model_with_rules<'a>(limit: Option<Duration>) -> Model<'a> {
    let mut model = new_empty_model();
    for row in 1..=300 {
        model._set(&format!("A{row}"), &(row * 37 % 101).to_string());
        model._set(&format!("B{row}"), ["", "open", "closed"][row % 3]);
        model._set(&format!("C{row}"), "=IF(MOD(ROW(),7)=0,1/0,A1*2)");
        model._set(&format!("D{row}"), "=TODAY()");
    }
    let (format, stop_if_true) = (super::conditional_formatting::red_fill(), false);
    let color = |rgb: &str| Color::Rgb(rgb.to_string());
    let formula = |text: &str| CfRuleInput::Formula {
        formula: text.to_string(),
        format: format.clone(),
        stop_if_true,
    };
    let mut add = |range: &str, rule: CfRuleInput| {
        model.add_conditional_formatting(0, range, rule).unwrap();
    };
    add(
        "A1:A40",
        CfRuleInput::ColorScale {
            thresholds: [
                (Cfvo::Min, "#FF0000"),
                (Cfvo::Formula("=$A$2".to_string()), "#00FF00"),
            ]
            .map(|(cfvo, rgb)| ColorScaleThreshold {
                cfvo,
                color: color(rgb),
            })
            .to_vec(),
        },
    );
    add(
        "A41:A80 C41:C80",
        CfRuleInput::DataBar {
            min: Some(Cfvo::Min),
            max: Some(Cfvo::Percentile(90.0)),
            positive_color: color("#0000FF"),
            negative_color: color("#FF0000"),
            is_gradient: true,
            show_value: true,
        },
    );
    add(
        "A81:A120",
        CfRuleInput::IconSet {
            thresholds: [(Icon::ArrowDown, 0.0), (Icon::ArrowUp, 50.0)]
                .map(|(icon, percent)| IconThreshold {
                    icon,
                    cfvo: Cfvo::Percent(percent),
                    color: color("#00FF00"),
                    is_strict: false,
                })
                .to_vec(),
            show_value: true,
        },
    );
    add(
        "A121:A160",
        CfRuleInput::CellIs {
            operator: ValueOperator::GreaterThan,
            formula: "=$A$3".to_string(),
            formula2: None,
            format: format.clone(),
            stop_if_true,
        },
    );
    add("A161:A200", formula("=AND($A161>10,MOD(ROW(),2)=0)"));
    add(
        "A201:A240",
        CfRuleInput::Top10 {
            rank: 5,
            percent: false,
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "A241:A300",
        CfRuleInput::AboveAverage {
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "B1:B100",
        CfRuleInput::Text {
            operator: TextOperator::Contains,
            value: "open".to_string(),
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "B101:B200",
        CfRuleInput::Blanks {
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "C81:C200",
        CfRuleInput::Errors {
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "C201:C300",
        CfRuleInput::DuplicateValues {
            format: format.clone(),
            stop_if_true,
        },
    );
    add(
        "D1:D300",
        CfRuleInput::TimePeriod {
            time_period: PeriodType::Today,
            date1: None,
            date2: None,
            format: format.clone(),
            stop_if_true,
        },
    );
    model.set_evaluation_time_limit(limit);
    model.evaluate();
    model
}

/// What the conditional formats draw in each cell.
fn drawn(model: &Model) -> Vec<String> {
    (1..=300)
        .flat_map(|row| (1..=4).map(move |column| (row, column)))
        .map(|(row, column)| {
            let style = model.get_extended_style_for_cell(0, row, column).unwrap();
            let fill = style.style.fill;
            format!("{fill:?} {:?} {:?}", style.icon, style.data_bar)
        })
        .collect()
}

#[test]
fn conditional_formats_done_in_time_draw_the_same_as_with_no_limit() {
    let expected = drawn(&model_with_rules(None));
    let kinds: std::collections::HashSet<&String> = expected.iter().collect();
    assert!(kinds.len() > 10, "{kinds:?}");
    let mut model = model_with_rules(Some(Duration::from_secs(60)));
    assert!(drawn(&model) == expected);
    assert!(model.late_cells().is_empty());
    // and after a change, and when they are drawn alone
    model._set("F1", "1");
    model.evaluate_changes();
    assert!(drawn(&model) == expected);
    model.set_theme(model.get_theme());
    assert!(drawn(&model) == expected);
    assert!(model.late_cells().is_empty());
}

#[test]
fn matrices_done_in_time_have_the_same_values_as_with_no_limit() {
    let values = |limit: Option<Duration>| {
        let mut model = new_empty_model();
        // enough numbers for the clock to be looked at within each function
        for row in 1..=60 {
            for column in 1..=60 {
                let value = (row * 31 + column * column * 17 + row * column * 7) % 97;
                let value = if row == column { value + 900 } else { value };
                model
                    .set_user_input(0, row, column, value.to_string())
                    .unwrap();
            }
        }
        model.add_sheet("Results").unwrap();
        let formulas = [
            "=MMULT(Sheet1!A1:BH60,Sheet1!A1:BH60)",
            "=MMULT(Sheet1!A1:BH60,TRANSPOSE(Sheet1!A1:BH60))",
            "=MINVERSE(Sheet1!A1:BH60)",
            "=MDETERM(Sheet1!A1:H8)",
            "=LINEST(Sheet1!A1:A60,Sheet1!B1:K60,TRUE,TRUE)",
            "=LOGEST(Sheet1!A1:A60+1,Sheet1!B1:K60)",
            "=TREND(Sheet1!A1:A60,Sheet1!B1:K60)",
            "=GROWTH(Sheet1!A1:A60+1,Sheet1!B1:K60)",
            // the errors are what they were too
            "=MINVERSE(Sheet1!A1:B2*0)",
            "=MDETERM(Sheet1!A1:B2*0)",
        ];
        for (index, formula) in formulas.iter().enumerate() {
            let row = 1 + 100 * index as i32;
            model
                .set_user_input(1, row, 1, formula.to_string())
                .unwrap();
        }
        model.set_evaluation_time_limit(limit);
        model.evaluate();
        assert!(model.late_cells().is_empty());
        let mut values = Vec::new();
        for row in 1..=1000 {
            for column in 1..=61 {
                values.push(model.get_cell_value_by_index(1, row, column).unwrap());
            }
        }
        values
    };
    let expected = values(None);
    assert!((0..8).all(|index| matches!(expected[index * 6100], CellValue::Number(_))));
    assert_eq!(expected[8 * 6100], CellValue::String("#NUM!".to_string()));
    assert_eq!(expected[9 * 6100], CellValue::Number(0.0));
    assert!(values(Some(Duration::from_secs(60))) == expected);
}

/// The functions that count or add up what a criterion picks, over a chain of
/// formulas that is deeper than the recursion goes, and constants beside it.
#[test]
fn counts_over_a_range_have_the_same_values_with_a_limit_and_are_late_past_it() {
    let formulas = [
        ("=COUNTIF(A1:B300,\">100\")", "200"),
        ("=COUNTIFS(A1:A300,\">100\",B1:B300,2)", "200"),
        ("=SUMIFS(B1:B300,A1:A300,\">100\")", "400"),
        ("=AVERAGEIF(A1:A300,\"<=3\")", "2"),
        ("=SUBTOTAL(9,A1:B300)", "45750"),
        ("=AGGREGATE(9,6,A1:B300)", "45750"),
        ("=COUNTA(A1:C300)", "600"),
        ("=COUNTBLANK(A1:C300)", "300"),
        ("=DCOUNT(E1:F4,\"n\",H1:H2)", "2"),
    ];
    let evaluated = |limit: Option<Duration>| {
        let mut model = new_empty_model();
        // read from the top, a chain is come to at its deep end first
        for row in 1..=299 {
            model._set(&format!("A{row}"), &format!("=A{}-1", row + 1));
        }
        model._set("A300", "300");
        for row in 1..=300 {
            model._set(&format!("B{row}"), "2");
        }
        for (cell, value) in [
            ("E1", "k"),
            ("F1", "n"),
            ("E2", "a"),
            ("F2", "1"),
            ("E3", "b"),
            ("F3", "2"),
            ("E4", "a"),
            ("F4", "3"),
            ("H1", "k"),
            ("H2", "a"),
        ] {
            model._set(cell, value);
        }
        model.add_sheet("Results").unwrap();
        for (index, (formula, _)) in formulas.iter().enumerate() {
            let formula = formula
                .replace("A1:", "Sheet1!A1:")
                .replace("(B1:", "(Sheet1!B1:")
                .replace(",B1:", ",Sheet1!B1:")
                .replace("E1:", "Sheet1!E1:")
                .replace("H1:", "Sheet1!H1:");
            model
                .set_user_input(1, index as i32 + 1, 1, formula)
                .unwrap();
        }
        model.set_evaluation_time_limit(limit);
        model.evaluate();
        model
    };
    for limit in [None, Some(Duration::from_secs(60))] {
        let model = evaluated(limit);
        for (index, (formula, expected)) in formulas.iter().enumerate() {
            let value = model._get_text_at(1, index as i32 + 1, 1);
            assert_eq!(value, *expected, "{formula}");
        }
        assert!(model.late_cells().is_empty());
    }
    let model = evaluated(Some(Duration::ZERO));
    for (index, (formula, _)) in formulas.iter().enumerate() {
        let value = model._get_text_at(1, index as i32 + 1, 1);
        assert_eq!(value, "#CALC!", "{formula}");
    }
}

#[test]
fn with_a_limit_that_is_not_reached_nothing_changes() {
    let mut model = model();
    model.set_evaluation_time_limit(Some(Duration::from_secs(60)));
    model.evaluate();
    assert_eq!(model._get_text("B2"), "100000");
    assert_eq!(model._get_text("B3"), "6");
    assert!(model.late_cells().is_empty());
}

#[test]
fn an_array_that_was_late_is_written_once_there_is_time() {
    let mut model = model();
    model
        .set_user_array_formula(0, 1, 7, 2, 3, "=B2+1")
        .unwrap();
    model._set("J1", "=E1:E3000*2");
    model.set_evaluation_time_limit(Some(Duration::ZERO));
    model.evaluate();
    for cell in ["G1", "H3", "J1"] {
        assert_eq!(model._get_text(cell), "#CALC!", "{cell}");
    }
    assert_eq!(model._get_text("J2"), "");
    model.set_evaluation_time_limit(Some(Duration::from_secs(60)));
    model.evaluate();
    for cell in ["G1", "H1", "H3"] {
        assert_eq!(model._get_text(cell), "100001", "{cell}");
    }
    assert_eq!(model._get_text("J3000"), "2");
    assert!(late(&model).is_empty());
}

/// The formula takes no time, the 20,000 cells of its array do.
#[test]
fn an_array_there_was_no_time_to_write_is_late_whatever_its_sheet_is_called() {
    for name in ["Sheet1", "Übersicht"] {
        let mut model = new_empty_model();
        model.rename_sheet_by_index(0, name).unwrap();
        model
            .set_user_input(0, 1, 1, "=SEQUENCE(20000)".to_string())
            .unwrap();
        model.set_evaluation_time_limit(Some(Duration::ZERO));
        model.evaluate();
        assert_eq!(model._get_text_at(0, 1, 1), "#CALC!", "{name}");
        assert_eq!(late(&model), ["A1"], "{name}");
        model.set_evaluation_time_limit(Some(Duration::from_secs(60)));
        model.evaluate();
        assert_eq!(model._get_text_at(0, 20_000, 1), "20000", "{name}");
        assert!(late(&model).is_empty(), "{name}");
    }
}

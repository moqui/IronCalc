#![allow(clippy::unwrap_used)]

//! What the arrays of an evaluation may take of memory together: a formula is
//! held to it as a whole, and lets go of what it no longer needs.

use crate::test::util::new_empty_model;
use crate::Model;

const MB: usize = 1024 * 1024;

/// A thousand numbers in A, and room for a few arrays of twenty times that.
fn model<'a>(formulas: &[(&str, &str)]) -> Model<'a> {
    let mut model = new_empty_model();
    for row in 1..=1000 {
        model._set(&format!("A{row}"), "2");
    }
    for (cell, formula) in formulas {
        model._set(cell, formula);
    }
    model.set_evaluation_memory_limit(Some(4 * MB));
    model.evaluate();
    model
}

#[test]
fn a_formula_is_held_to_the_limit_as_a_whole() {
    // Each of the three arrays takes about 2 MB
    let model = model(&[
        ("C1", "=SUM(SEQUENCE(20000))"),
        (
            "C2",
            "=LET(a,SEQUENCE(20000),b,SEQUENCE(20000),c,SEQUENCE(20000),SUM(a)+SUM(b)+SUM(c))",
        ),
        ("C3", "=C1+1"),
        ("C4", "=SUM(A1:A1000*3)"),
    ]);
    assert_eq!(model._get_text("C1"), "200010000");
    assert_eq!(model._get_text("C2"), "#ERROR!");
    assert_eq!(model._get_text("C3"), "200010001");
    assert_eq!(model._get_text("C4"), "6000");
}

#[test]
fn what_is_no_longer_needed_does_not_count() {
    // Each adds up arrays of far more than the limit, but few at a time
    let model = model(&[
        (
            "C1",
            "=REDUCE(0,SEQUENCE(200),LAMBDA(t,x,t+SUM(A1:A1000*x)))",
        ),
        ("C2", "=SUM(MAP(SEQUENCE(200),LAMBDA(x,SUM(A1:A1000*x))))"),
        (
            "C3",
            "=SUM(A1:A1000*1)+SUM(A1:A1000*2)+SUM(A1:A1000*3)+SUM(A1:A1000*4)+SUM(A1:A1000*5)\
             +SUM(A1:A1000*6)+SUM(A1:A1000*7)+SUM(A1:A1000*8)+SUM(A1:A1000*9)+SUM(A1:A1000*10)",
        ),
    ]);
    assert_eq!(model._get_text("C1"), "40200000");
    assert_eq!(model._get_text("C2"), "40200000");
    assert_eq!(model._get_text("C3"), "110000");
}

#[test]
fn without_a_limit_of_its_own_a_model_has_the_usual_one() {
    let mut model = model(&[(
        "C2",
        "=LET(a,SEQUENCE(20000),b,SEQUENCE(20000),c,SEQUENCE(20000),SUM(a)+SUM(b)+SUM(c))",
    )]);
    model.set_evaluation_memory_limit(None);
    model.evaluate();
    assert_eq!(model._get_text("C2"), "600030000");
}

#[test]
fn sumproduct_reads_whole_columns() {
    let model = {
        let mut model = new_empty_model();
        for row in 1..=5000 {
            model._set(&format!("A{row}"), &row.to_string());
            model._set(&format!("B{row}"), "2");
        }
        model._set("D1", "=SUMPRODUCT(A:A,B:B)");
        model._set("D2", "=SUMPRODUCT(A1:B5000)");
        model.set_evaluation_time_limit(Some(std::time::Duration::from_secs(60)));
        model.evaluate();
        model
    };
    assert_eq!(model._get_text("D1"), "25005000");
    assert_eq!(model._get_text("D2"), "12512500");
}

#[test]
fn an_array_counts_for_the_cells_it_is_written_to() {
    let mut model = model(&[]);
    // A declared area of one cell shows the first value of its array
    for row in 1..=20 {
        model
            .set_user_array_formula(0, row, 3, 1, 1, "=SEQUENCE(20000)")
            .unwrap();
    }
    // An array with something in its way is not written
    for column in ["E", "F", "G", "H", "I", "J", "K", "L"] {
        model._set(&format!("{column}1"), "=SEQUENCE(20000)");
        model._set(&format!("{column}9"), "x");
    }
    model._set("N1", "=SEQUENCE(20000)");
    model.evaluate();
    for row in 1..=20 {
        assert_eq!(model._get_text(&format!("C{row}")), "1");
    }
    assert_eq!(model._get_text("E1"), "#SPILL!");
    assert_eq!(model._get_text("N20000"), "20000");
}

#[test]
fn a_function_that_takes_an_empty_cell_as_0_reads_a_range_as_before() {
    let mut model = new_empty_model();
    for (cell, value) in [
        ("A1", "2"),
        ("A2", "3"),
        ("A4", "4"),
        ("B1", "-1000"),
        ("B2", "1100"),
        ("C1", "2025-01-01"),
        ("C2", "2026-01-01"),
        ("D1", "=MULTINOMIAL(A1:A5)"),
        ("D2", "=ROUND(XIRR(B1:B2,C1:C2),6)"),
    ] {
        model._set(cell, value);
    }
    model.set_evaluation_memory_limit(Some(4 * MB));
    model.evaluate();
    assert_eq!(model._get_text("D1"), "1260");
    assert_eq!(model._get_text("D2"), "0.1");
}

#[test]
fn a_declared_area_with_no_room_is_left_as_it_is() {
    let mut model = model(&[]);
    // Each area takes about 1 MB, and shows one value in all of its cells
    for column in 3..=7 {
        model
            .set_user_array_formula(0, 1, column, 1, 20_000, "=SUM(A1:A1000)")
            .unwrap();
    }
    model.evaluate();
    let shown = |model: &Model| -> Vec<String> {
        ["C1", "C20000", "F20000", "G1", "G2", "G20000"]
            .iter()
            .map(|cell| model._get_text(cell))
            .collect()
    };
    assert_eq!(
        shown(&model),
        ["2000", "2000", "2000", "#SPILL!", "#SPILL!", "#SPILL!"]
    );
    // The area is still the formula's, and is written once there is room
    model.set_evaluation_memory_limit(None);
    model.evaluate();
    assert_eq!(shown(&model), ["2000"; 6]);
}

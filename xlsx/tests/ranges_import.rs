#![allow(clippy::unwrap_used)]

//! Elements of a workbook that stand for many cells: an array formula over a
//! long area, a link on a range and merged cells.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};

use ironcalc::base::types::Link;
use ironcalc::base::Model;
use ironcalc::export::save_xlsx_to_writer;
use ironcalc::import::load_from_xlsx_bytes;

const ROWS: i32 = 30_000;

/// The workbook of `model` written to xlsx, with `more` put before the end of
/// its first sheet, and read again.
fn round_trip(model: &Model, more: &str) -> Model<'static> {
    let written = save_xlsx_to_writer(model, Cursor::new(Vec::new()))
        .unwrap()
        .into_inner();
    let mut archive = zip::ZipArchive::new(Cursor::new(written)).unwrap();
    let mut changed = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..archive.len() {
        let mut part = archive.by_index(index).unwrap();
        let name = part.name().unwrap().to_string();
        let mut bytes = Vec::new();
        part.read_to_end(&mut bytes).unwrap();
        if name == "xl/worksheets/sheet1.xml" {
            bytes = String::from_utf8(bytes)
                .unwrap()
                .replace("</sheetData>", &format!("</sheetData>{more}"))
                .into_bytes();
        }
        changed
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        changed.write_all(&bytes).unwrap();
    }
    let bytes = changed.finish().unwrap().into_inner();
    load_from_xlsx_bytes(&bytes, "ranges", "en", "UTC", "en").unwrap()
}

#[test]
fn an_array_formula_over_a_long_area_is_read() {
    let mut model = Model::new_empty("ranges", "en", "UTC", "en").unwrap();
    model.set_user_input(0, 1, 1, "3".to_string()).unwrap();
    model
        .set_user_array_formula(0, 1, 2, 2, ROWS, "=A1*2")
        .unwrap();
    model.evaluate();
    let mut read = round_trip(&model, "");
    read.set_user_input(0, 1, 1, "4".to_string()).unwrap();
    read.evaluate();
    for (row, column) in [(1, 2), (1, 3), (ROWS, 2), (ROWS, 3)] {
        assert_eq!(
            read.get_formatted_cell_value(0, row, column).unwrap(),
            "8",
            "row {row}, column {column}"
        );
    }
    assert!(read.set_user_input(0, ROWS, 3, "1".to_string()).is_err());
}

#[test]
fn links_and_merged_cells_over_ranges_are_read() {
    let mut model = Model::new_empty("ranges", "en", "UTC", "en").unwrap();
    for row in 1..=100 {
        for column in 1..=6 {
            model
                .set_user_input(0, row, column, "1".to_string())
                .unwrap();
        }
    }
    let read = round_trip(
        &model,
        r#"<mergeCells count="2"><mergeCell ref="D1:D1048576"/><mergeCell ref="A5:B6"/></mergeCells>
        <hyperlinks>
            <hyperlink ref="A1:A5000" location="Sheet1!A1"/>
            <hyperlink ref="B1:B1048576" location="Sheet1!A2" tooltip="The second"/>
        </hyperlinks>"#,
    );
    let sheet = &read.workbook.worksheets[0];
    assert_eq!(sheet.merged_cells.len(), 2);
    let emptied: HashMap<i32, i32> = (1..=6)
        .map(|column| {
            let empty = (1..=100)
                .filter(|&row| read.is_empty_cell(0, row, column).unwrap())
                .count();
            (column, empty as i32)
        })
        .collect();
    assert_eq!(
        emptied,
        HashMap::from([(1, 1), (2, 2), (3, 0), (4, 99), (5, 0), (6, 0)])
    );
    // Every cell of a range has the link, and the first one of a whole column
    assert_eq!(sheet.links.len(), 5001);
    let first = Link::Internal {
        location: "Sheet1!A1".to_string(),
        tooltip: None,
    };
    assert_eq!(sheet.links.get(&(5000, 1)), Some(&first));
    assert!(sheet.links.contains_key(&(1, 2)));
}

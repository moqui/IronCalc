//! The merged cells of a worksheet, gone through from the top of the sheet
//! with the merged cells a row meets at hand: a sheet may have very many.

use std::collections::BTreeMap;

use ironcalc_base::types::{Cell, MergedCell, SheetData};

/// The merged cells that hold cells of the row that is gone to. No two of them
/// intersect, so the one that holds a cell is the last that starts at its
/// column or before it.
#[derive(Default)]
struct OpenMergedCells {
    /// By first column. One that ends above the row is here until another
    /// takes its columns.
    by_column: BTreeMap<i32, MergedCell>,
}

impl OpenMergedCells {
    /// Adds a merged cell that starts at the row gone to, or below the ones
    /// before it. False, and it is not added, if it intersects one of them.
    fn open(&mut self, merged_cell: MergedCell) -> bool {
        while let Some((&column, other)) = self
            .by_column
            .range(..=merged_cell.last_column())
            .next_back()
        {
            if other.last_column() < merged_cell.column {
                break;
            }
            if other.last_row() >= merged_cell.row {
                return false;
            }
            self.by_column.remove(&column);
        }
        self.by_column.insert(merged_cell.column, merged_cell);
        true
    }

    /// The merged cell that holds a cell of the row gone to.
    fn holding(&self, row: i32, column: i32) -> Option<&MergedCell> {
        let (_, merged_cell) = self.by_column.range(..=column).next_back()?;
        merged_cell.contains(row, column).then_some(merged_cell)
    }
}

/// Takes out the merged cells that intersect another one: the engine needs that
/// none do. Of two, the one that starts first on the sheet stays, by row and
/// then by column.
pub(super) fn retain_disjoint(merged_cells: &mut Vec<MergedCell>) {
    let mut order: Vec<usize> = (0..merged_cells.len()).collect();
    order.sort_by_key(|&index| (merged_cells[index].row, merged_cells[index].column));
    let mut open = OpenMergedCells::default();
    let mut disjoint = vec![false; merged_cells.len()];
    for index in order {
        disjoint[index] = open.open(merged_cells[index]);
    }
    let mut disjoint = disjoint.into_iter();
    merged_cells.retain(|_| disjoint.next().unwrap_or(false));
}

/// Takes the content out of the cells that a merged cell covers. They must not
/// hold any (an engine invariant); Excel leaves them empty but third-party
/// producers sometimes leave values behind. They keep their styles.
pub(super) fn clear_covered_cells(sheet_data: &mut SheetData, merged_cells: &[MergedCell]) {
    if merged_cells.is_empty() {
        return;
    }
    let mut order = merged_cells.to_vec();
    order.sort_by_key(|merged_cell| (merged_cell.row, merged_cell.column));
    let mut next = order.into_iter().peekable();
    let mut open = OpenMergedCells::default();
    let mut last_row = 0;
    let mut covered = Vec::new();
    for row in sheet_data.rows() {
        while let Some(merged_cell) = next.next_if(|merged_cell| merged_cell.row <= row) {
            last_row = last_row.max(merged_cell.last_row());
            open.open(merged_cell);
        }
        if row > last_row {
            continue;
        }
        for (column, cell) in sheet_data.cells_in_row_between(row, 1, 16_384) {
            if matches!(cell.as_ref(), Cell::EmptyCell { .. }) {
                continue;
            }
            let is_covered = open
                .holding(row, column)
                .is_some_and(|merged_cell| (merged_cell.row, merged_cell.column) != (row, column));
            if is_covered {
                covered.push((column, cell.get_style()));
            }
        }
        for (column, s) in covered.drain(..) {
            if let Some(cell) = sheet_data.cell_mut(row, column) {
                *cell = Cell::EmptyCell { s };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(row: i32, column: i32, last_row: i32, last_column: i32) -> MergedCell {
        MergedCell {
            row,
            column,
            width: last_column - column + 1,
            height: last_row - row + 1,
        }
    }

    #[test]
    fn merged_cells_stay_in_the_order_of_the_file() {
        // Side by side, one under another, and a wide one under narrow ones
        let all = vec![
            merged(20, 1, 21, 9),
            merged(1, 1, 2, 2),
            merged(1, 3, 9, 3),
            merged(3, 1, 3, 2),
            merged(10, 2, 12, 4),
            merged(1, 5, 1_048_576, 5),
        ];
        let mut kept = all.clone();
        retain_disjoint(&mut kept);
        // The last one goes through the wide one
        assert_eq!(kept, all[1..].to_vec());

        let mut kept = all[..5].to_vec();
        retain_disjoint(&mut kept);
        assert_eq!(kept, all[..5].to_vec());
    }

    #[test]
    fn what_a_merged_cell_covers_is_emptied_and_nothing_else() {
        let number = |v: f64| Cell::NumberCell { v, s: 3 };
        let mut sheet_data = SheetData::new();
        for row in 1..=30 {
            for column in 1..=6 {
                sheet_data.set_cell(row, column, number(f64::from(row * 10 + column)));
            }
        }
        let merged_cells = [
            merged(12, 2, 14, 5),
            merged(1, 1, 2, 2),
            merged(2, 4, 20, 4),
            merged(25, 1, 1_048_576, 16_384),
        ];
        let mut merged_cells = merged_cells.to_vec();
        retain_disjoint(&mut merged_cells);
        assert_eq!(merged_cells.len(), 3);
        clear_covered_cells(&mut sheet_data, &merged_cells);
        for row in 1..=30 {
            for column in 1..=6 {
                let is_covered = merged_cells.iter().any(|merged_cell| {
                    merged_cell.contains(row, column)
                        && (merged_cell.row, merged_cell.column) != (row, column)
                });
                let expected = if is_covered {
                    Cell::EmptyCell { s: 3 }
                } else {
                    number(f64::from(row * 10 + column))
                };
                assert_eq!(
                    sheet_data.cell(row, column).as_deref(),
                    Some(&expected),
                    "row {row}, column {column}"
                );
            }
        }
    }
}

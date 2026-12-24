use crate::{
    calc_result::CalcResult,
    expressions::{
        parser::{ArrayNode, Node},
        token::Error,
        types::CellReferenceIndex,
    },
    functions::math_and_trigonometry::array_size::{size_of, Building},
    model::Model,
};

impl<'a> Model<'a> {
    // ── CHOOSECOLS ────────────────────────────────────────────────────────────

    /// `=CHOOSECOLS(array, col_num1, [col_num2], ...)`
    ///
    /// Returns the specified columns from an array or range.
    /// Column numbers are 1-based; negative numbers select from the right.
    pub(crate) fn fn_choosecols(&mut self, args: &[Node], cell: CellReferenceIndex) -> CalcResult {
        if args.len() < 2 {
            return CalcResult::new_args_number_error(cell);
        }

        let data = match self.eval_to_array(&args[0], cell) {
            Ok(d) => d,
            Err(e) => return e,
        };

        if data.is_empty() || data[0].is_empty() {
            return CalcResult::Array(vec![]);
        }

        let num_cols = data[0].len() as i64;

        let mut col_indices: Vec<usize> = Vec::with_capacity(args.len() - 1);
        for arg in &args[1..] {
            let n = match self.get_number(arg, cell) {
                Ok(n) => n as i64,
                Err(e) => return e,
            };
            if n == 0 || n.unsigned_abs() > num_cols.unsigned_abs() {
                return CalcResult::new_error(
                    Error::VALUE,
                    cell,
                    "Column number out of range".to_string(),
                );
            }
            let idx = if n > 0 {
                (n - 1) as usize
            } else {
                (num_cols + n) as usize
            };
            col_indices.push(idx);
        }

        if let Err(error) =
            self.evaluation
                .check_size(data.len(), col_indices.len(), size_of(&data), cell)
        {
            return error;
        }
        let mut building = Building::default();
        let mut result = Vec::with_capacity(data.len());
        for row in &data {
            let row: Vec<ArrayNode> = col_indices.iter().map(|&c| row[c].clone()).collect();
            if !row.iter().all(|value| building.counts(value)) {
                return Building::error(cell);
            }
            result.push(row);
        }

        CalcResult::Array(result)
    }

    // ── CHOOSEROWS ────────────────────────────────────────────────────────────

    /// `=CHOOSEROWS(array, row_num1, [row_num2], ...)`
    ///
    /// Returns the specified rows from an array or range.
    /// Row numbers are 1-based; negative numbers select from the bottom.
    pub(crate) fn fn_chooserows(&mut self, args: &[Node], cell: CellReferenceIndex) -> CalcResult {
        if args.len() < 2 {
            return CalcResult::new_args_number_error(cell);
        }

        let data = match self.eval_to_array(&args[0], cell) {
            Ok(d) => d,
            Err(e) => return e,
        };

        if data.is_empty() {
            return CalcResult::Array(vec![]);
        }

        let num_rows = data.len() as i64;

        if let Err(error) =
            self.evaluation
                .check_size(args.len() - 1, data[0].len(), size_of(&data), cell)
        {
            return error;
        }
        let mut building = Building::default();
        let mut result = Vec::with_capacity(args.len() - 1);
        for arg in &args[1..] {
            let n = match self.get_number(arg, cell) {
                Ok(n) => n as i64,
                Err(e) => return e,
            };
            if n == 0 || n.unsigned_abs() > num_rows.unsigned_abs() {
                return CalcResult::new_error(
                    Error::VALUE,
                    cell,
                    "Row number out of range".to_string(),
                );
            }
            let idx = if n > 0 {
                (n - 1) as usize
            } else {
                (num_rows + n) as usize
            };
            if !data[idx].iter().all(|value| building.counts(value)) {
                return Building::error(cell);
            }
            result.push(data[idx].clone());
        }

        CalcResult::Array(result)
    }
}

use crate::{
    calc_result::CalcResult,
    expressions::{
        parser::{ArrayNode, Node},
        token::Error,
        types::CellReferenceIndex,
    },
    model::Model,
};

/// The number of ways to choose `k` of `n`, infinite when it is too large.
fn choose(n: f64, k: f64) -> f64 {
    let steps = k.min(n - k);
    let (mut result, mut i) = (1.0, 0.0);
    while i < steps {
        result *= (n - i) / (i + 1.0);
        if !f64::is_finite(result) {
            return f64::INFINITY;
        }
        i += 1.0;
    }
    result
}

impl<'a> Model<'a> {
    // ── MULTINOMIAL ───────────────────────────────────────────────────────────

    /// `=MULTINOMIAL(number1, [number2], ...)`
    ///
    /// Returns `(n1 + n2 + ... + nk)! / (n1! * n2! * ... * nk!)`.
    /// All arguments must be non-negative integers (or numbers truncated to int).
    pub(crate) fn fn_multinomial(&mut self, args: &[Node], cell: CellReferenceIndex) -> CalcResult {
        if args.is_empty() {
            return CalcResult::new_args_number_error(cell);
        }

        let mut values: Vec<u64> = Vec::new();

        for arg in args {
            match self.evaluate_node_in_context(arg, cell) {
                CalcResult::Number(v) => {
                    if v < 0.0 {
                        return CalcResult::new_error(
                            Error::NUM,
                            cell,
                            "MULTINOMIAL requires non-negative values".to_string(),
                        );
                    }
                    values.push(v.trunc() as u64);
                }
                CalcResult::Range { left, right } => {
                    if left.sheet != right.sheet {
                        return CalcResult::new_error(
                            Error::VALUE,
                            cell,
                            "Ranges are in different sheets".to_string(),
                        );
                    }
                    // An empty cell is a 0, so there is a value for every cell
                    let each = std::mem::size_of::<u64>();
                    if let Err(refused) = self.keep_range(left, right, each, cell) {
                        return refused;
                    }
                    for row in left.row..=right.row {
                        for column in left.column..=right.column {
                            match self.evaluate_cell(
                                crate::expressions::types::CellReferenceIndex {
                                    sheet: left.sheet,
                                    row,
                                    column,
                                },
                            ) {
                                CalcResult::Number(v) => {
                                    if v < 0.0 {
                                        return CalcResult::new_error(
                                            Error::NUM,
                                            cell,
                                            "MULTINOMIAL requires non-negative values".to_string(),
                                        );
                                    }
                                    values.push(v.trunc() as u64);
                                }
                                CalcResult::EmptyCell | CalcResult::EmptyArg => values.push(0),
                                err @ CalcResult::Error { .. } => return err,
                                _ => {
                                    return CalcResult::new_error(
                                        Error::VALUE,
                                        cell,
                                        "MULTINOMIAL requires numeric values".to_string(),
                                    )
                                }
                            }
                        }
                    }
                }
                CalcResult::Array(arr) => {
                    for row in arr {
                        for node in row {
                            match node {
                                ArrayNode::Number(v) => {
                                    if v < 0.0 {
                                        return CalcResult::new_error(
                                            Error::NUM,
                                            cell,
                                            "MULTINOMIAL requires non-negative values".to_string(),
                                        );
                                    }
                                    values.push(v.trunc() as u64);
                                }
                                ArrayNode::Empty => values.push(0),
                                ArrayNode::Error(e) => {
                                    return CalcResult::Error {
                                        error: e,
                                        origin: cell,
                                        message: String::new(),
                                    }
                                }
                                _ => {
                                    return CalcResult::new_error(
                                        Error::VALUE,
                                        cell,
                                        "MULTINOMIAL requires numeric values".to_string(),
                                    )
                                }
                            }
                        }
                    }
                }
                CalcResult::EmptyCell | CalcResult::EmptyArg => values.push(0),
                err @ CalcResult::Error { .. } => return err,
                _ => {
                    return CalcResult::new_error(
                        Error::VALUE,
                        cell,
                        "MULTINOMIAL requires numeric values".to_string(),
                    )
                }
            }
        }

        // (sum)! / (n1! * n2! * ... * nk!): for each value the ways to choose it
        // of it and those before it
        let (mut sum, mut result) = (0.0, 1.0);
        for value in values {
            sum += value as f64;
            result *= choose(sum, value as f64);
            if !f64::is_finite(result) {
                break;
            }
        }
        if !result.is_finite() {
            return CalcResult::new_error(
                Error::NUM,
                cell,
                "MULTINOMIAL: result overflow".to_string(),
            );
        }
        CalcResult::Number(result.round())
    }
}

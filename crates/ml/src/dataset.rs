//! The training set, read from the CSV text `build_dataset` writes.

use domain::analytics::FEATURE_NAMES;
use domain::DatasetRow;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::error::MlError;

/// Preset parameters the model reads next to the candle features.
const PRESET_COLUMNS: [&str; 3] = ["stop_atr", "tp_atr", "horizon_hours"];

/// Width of a model row: the candle features and the three preset parameters.
pub const MODEL_FEATURE_COUNT: usize = FEATURE_NAMES.len() + PRESET_COLUMNS.len();

/// Names of the model columns, in order.
pub const MODEL_FEATURE_NAMES: [&str; MODEL_FEATURE_COUNT] = {
    let mut names = [""; MODEL_FEATURE_COUNT];
    let mut i = 0;
    while i < FEATURE_NAMES.len() {
        names[i] = FEATURE_NAMES[i];
        i += 1;
    }
    let mut j = 0;
    while j < PRESET_COLUMNS.len() {
        names[i + j] = PRESET_COLUMNS[j];
        j += 1;
    }
    names
};

/// Labelled rows ready for training.
#[derive(Debug, Clone, Default)]
pub struct TrainingSet {
    /// Number of rows.
    pub rows: usize,
    /// Feature values, column-major (`x[col * rows + row]`), as the trainer wants them.
    pub x: Vec<f64>,
    /// The label: 1 when the trade was viable, else 0.
    pub y: Vec<f64>,
    /// Decision time of each row's candle (Unix ms); the three presets of a candle share it.
    pub decision_ms: Vec<i64>,
    /// Net return of each row's trade after costs and funding.
    pub net_return: Vec<Decimal>,
    /// When each row's entry filled (Unix ms).
    pub entry_ms: Vec<i64>,
    /// When each row's trade closed (Unix ms): the end of the label's look-ahead window.
    pub exit_ms: Vec<i64>,
    /// The preset name (`A`, `B`, `C`) of each row.
    pub preset: Vec<String>,
    /// The model rows in fixed-point, row-major, the same numbers `x` holds.
    pub decimal_rows: Vec<Vec<Decimal>>,
}

impl TrainingSet {
    /// Parses the dataset text. Only `labeled` rows are kept, in file order; the header must be
    /// exactly the one `build_dataset` writes.
    pub fn from_csv(text: &str) -> Result<Self, MlError> {
        let mut lines = text.lines();
        let header_line = lines
            .next()
            .ok_or_else(|| MlError::Dataset("empty file".to_string()))?;
        let header: Vec<&str> = header_line.split(',').collect();
        let expected = DatasetRow::csv_header();
        if header.len() != expected.len() || header.iter().zip(&expected).any(|(a, b)| a != b) {
            return Err(MlError::Dataset("the header is not the dataset's".into()));
        }
        let index_of = |name: &str| -> Result<usize, MlError> {
            header
                .iter()
                .position(|h| *h == name)
                .ok_or_else(|| MlError::Dataset(format!("no column {name}")))
        };
        let model_cols: Vec<usize> = MODEL_FEATURE_NAMES
            .iter()
            .map(|n| index_of(n))
            .collect::<Result<_, _>>()?;
        let (c_status, c_viable, c_ms, c_ret) = (
            index_of("status")?,
            index_of("viable")?,
            index_of("decision_ms")?,
            index_of("net_return")?,
        );
        let (c_entry, c_exit, c_preset) = (
            index_of("entry_ms")?,
            index_of("exit_ms")?,
            index_of("preset")?,
        );

        let mut set = TrainingSet::default();
        for (n, line) in lines.enumerate() {
            let line_no = n + 2;
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split(',').collect();
            if fields.len() != header.len() {
                return Err(MlError::Dataset(format!(
                    "line {line_no}: wrong field count"
                )));
            }
            if fields[c_status] != "labeled" {
                continue;
            }
            let decimal = |col: usize| -> Result<Decimal, MlError> {
                fields[col]
                    .parse::<Decimal>()
                    .map_err(|e| MlError::Dataset(format!("line {line_no}: {e}")))
            };
            let row: Vec<Decimal> = model_cols
                .iter()
                .map(|c| decimal(*c))
                .collect::<Result<_, _>>()?;
            let label = match fields[c_viable] {
                "1" => 1.0,
                "0" => 0.0,
                other => {
                    return Err(MlError::Dataset(format!(
                        "line {line_no}: viable is {other:?}"
                    )))
                }
            };
            let ms = fields[c_ms]
                .parse::<i64>()
                .map_err(|e| MlError::Dataset(format!("line {line_no}: {e}")))?;
            let millis = |col: usize| -> Result<i64, MlError> {
                fields[col]
                    .parse::<i64>()
                    .map_err(|e| MlError::Dataset(format!("line {line_no}: {e}")))
            };
            set.entry_ms.push(millis(c_entry)?);
            set.exit_ms.push(millis(c_exit)?);
            set.preset.push(fields[c_preset].to_string());
            set.net_return.push(decimal(c_ret)?);
            set.decision_ms.push(ms);
            set.y.push(label);
            set.decimal_rows.push(row);
        }
        set.rows = set.y.len();
        set.x = column_major(&set.decimal_rows)?;
        Ok(set)
    }

    /// A set from model rows (each [`MODEL_FEATURE_COUNT`] wide) and their labels; for tests and
    /// tools that build data without a file.
    pub fn from_rows(
        decimal_rows: Vec<Vec<Decimal>>,
        y: Vec<f64>,
        decision_ms: Vec<i64>,
    ) -> Result<Self, MlError> {
        if decimal_rows.len() != y.len() || y.len() != decision_ms.len() {
            return Err(MlError::Dataset(
                "rows, labels and times differ in length".into(),
            ));
        }
        if decimal_rows.iter().any(|r| r.len() != MODEL_FEATURE_COUNT) {
            return Err(MlError::Dataset("a row has the wrong width".into()));
        }
        Ok(Self {
            rows: y.len(),
            x: column_major(&decimal_rows)?,
            net_return: vec![Decimal::ZERO; y.len()],
            entry_ms: decision_ms.clone(),
            exit_ms: decision_ms.clone(),
            preset: vec!["A".to_string(); y.len()],
            y,
            decision_ms,
            decimal_rows,
        })
    }

    /// The rows from `start` up to `stop` (row indices), as a set of their own.
    pub fn slice(&self, start: usize, stop: usize) -> Result<Self, MlError> {
        let stop = stop.min(self.rows);
        let start = start.min(stop);
        let decimal_rows = self.decimal_rows[start..stop].to_vec();
        Ok(Self {
            rows: stop - start,
            x: column_major(&decimal_rows)?,
            y: self.y[start..stop].to_vec(),
            decision_ms: self.decision_ms[start..stop].to_vec(),
            net_return: self.net_return[start..stop].to_vec(),
            entry_ms: self.entry_ms[start..stop].to_vec(),
            exit_ms: self.exit_ms[start..stop].to_vec(),
            preset: self.preset[start..stop].to_vec(),
            decimal_rows,
        })
    }

    /// The rows at `indices`, in that order, as a set of their own.
    pub fn subset(&self, indices: &[usize]) -> Result<Self, MlError> {
        if indices.iter().any(|i| *i >= self.rows) {
            return Err(MlError::Dataset("a row index is out of range".into()));
        }
        let decimal_rows: Vec<Vec<Decimal>> = indices
            .iter()
            .map(|i| self.decimal_rows[*i].clone())
            .collect();
        Ok(Self {
            rows: indices.len(),
            x: column_major(&decimal_rows)?,
            y: indices.iter().map(|i| self.y[*i]).collect(),
            decision_ms: indices.iter().map(|i| self.decision_ms[*i]).collect(),
            net_return: indices.iter().map(|i| self.net_return[*i]).collect(),
            entry_ms: indices.iter().map(|i| self.entry_ms[*i]).collect(),
            exit_ms: indices.iter().map(|i| self.exit_ms[*i]).collect(),
            preset: indices.iter().map(|i| self.preset[*i].clone()).collect(),
            decimal_rows,
        })
    }

    /// The same rows with every model column outside `keep` set to zero, so a booster cannot
    /// split on them. Used for the presets-only baseline.
    pub fn keeping_columns(&self, keep: &[usize]) -> Result<Self, MlError> {
        let mut copy = self.clone();
        for row in &mut copy.decimal_rows {
            for (col, value) in row.iter_mut().enumerate() {
                if !keep.contains(&col) {
                    *value = Decimal::ZERO;
                }
            }
        }
        copy.x = column_major(&copy.decimal_rows)?;
        Ok(copy)
    }

    /// The rows of one feature column.
    pub fn column(&self, col: usize) -> &[f64] {
        &self.x[col * self.rows..(col + 1) * self.rows]
    }
}

/// Rows of decimals as the trainer's column-major floats: the one place Decimal becomes f64.
fn column_major(rows: &[Vec<Decimal>]) -> Result<Vec<f64>, MlError> {
    let mut x = Vec::with_capacity(rows.len() * MODEL_FEATURE_COUNT);
    for col in 0..MODEL_FEATURE_COUNT {
        for row in rows {
            let value = row
                .get(col)
                .and_then(|d| d.to_f64())
                .filter(|v| v.is_finite())
                .ok_or_else(|| MlError::Dataset("a value is not a finite number".into()))?;
            x.push(value);
        }
    }
    Ok(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dataset text with the given `(status, viable)` rows; feature values follow the row index.
    pub fn csv(rows: &[(&str, &str)]) -> String {
        let header = DatasetRow::csv_header();
        let mut out = header.join(",");
        out.push('\n');
        for (i, (status, viable)) in rows.iter().enumerate() {
            let mut fields = vec!["0".to_string(); header.len()];
            for (c, name) in header.iter().enumerate() {
                if MODEL_FEATURE_NAMES.contains(&name.as_str()) {
                    fields[c] = format!("{}.5", i + c);
                }
            }
            let at = |name: &str| header.iter().position(|h| h == name).unwrap_or(0);
            fields[at("decision_ms")] = (1000 * (i as i64)).to_string();
            fields[at("status")] = (*status).to_string();
            fields[at("viable")] = (*viable).to_string();
            fields[at("net_return")] = "-0.01".to_string();
            out.push_str(&fields.join(","));
            out.push('\n');
        }
        out
    }

    #[test]
    fn it_keeps_labeled_rows_in_order() {
        let text = csv(&[
            ("labeled", "1"),
            ("unfilled", ""),
            ("labeled", "0"),
            ("unresolved", ""),
            ("labeled", "1"),
        ]);
        let set = TrainingSet::from_csv(&text).unwrap();
        assert_eq!(set.rows, 3);
        assert_eq!(set.y, vec![1.0, 0.0, 1.0]);
        assert_eq!(set.decision_ms, vec![0, 2000, 4000]);
        assert_eq!(set.x.len(), 3 * MODEL_FEATURE_COUNT);
        // Column-major: column 0 holds the first feature of each kept row.
        assert_eq!(set.column(0).len(), 3);
        assert!(set.column(0)[0] < set.column(0)[1]);
    }

    #[test]
    fn a_wrong_header_or_bad_value_is_an_error() {
        let good = csv(&[("labeled", "1")]);
        assert!(TrainingSet::from_csv(&good.replacen("ret_1", "ret_2", 1)).is_err());
        assert!(TrainingSet::from_csv("").is_err());
        assert!(TrainingSet::from_csv(&good.replace(",1\n", ",maybe\n")).is_err());
        let short = good.lines().next().unwrap_or("").to_string() + "\n1,2,3\n";
        assert!(TrainingSet::from_csv(&short).is_err());
        // NaN does not parse as a Decimal.
        assert!(TrainingSet::from_csv(&good.replace("1.5", "NaN")).is_err());
    }

    #[test]
    fn slice_is_a_consistent_subset() {
        let text = csv(&[("labeled", "1"), ("labeled", "0"), ("labeled", "1")]);
        let set = TrainingSet::from_csv(&text).unwrap();
        let part = set.slice(1, 3).unwrap();
        assert_eq!(part.rows, 2);
        assert_eq!(part.y, vec![0.0, 1.0]);
        assert_eq!(part.column(0), &set.column(0)[1..3]);
    }
}

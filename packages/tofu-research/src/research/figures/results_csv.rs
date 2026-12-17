//! Decide column roles once, before reading observations. A failed observation
//! invalidates the chart, including a chart restored from a previous run.
use super::{
    render_bar_chart_tex, render_line_chart_tex, BarChartSpec, BarDatum, BarSeries, LineChartSpec,
    LinePoint, LineSeries,
};
use csv::{ReaderBuilder, StringRecord, Trim};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Serialize)]
pub struct ResultsChart {
    #[serde(skip)]
    pub tex: String,
    pub kind: &'static str,
    pub rows: usize,
    pub x: Option<String>,
    pub y: String,
    pub error: Option<String>,
    pub fixed_x: Option<f64>,
}

#[derive(Clone, Copy)]
enum Layout {
    Categories,
    XY,
    Series,
}

fn plain_label(label: &str, row: usize) -> Result<&str, String> {
    // CSV is data. The typed figure API alone accepts inline TeX.
    if label.is_empty() || label.contains(['\\', '$']) || label.chars().any(char::is_control) {
        return Err(format!(
            "record {row}: expected a nonempty plain-text label"
        ));
    }
    Ok(label)
}

fn read_record(row: usize, record: csv::Result<StringRecord>) -> Result<StringRecord, String> {
    record.map_err(|_| format!("record {row}: inconsistent CSV column count"))
}

/// Supports method,score[,err] and series,x,y[,err]. Three numeric roles
/// cannot be recovered from unlabelled triples; never infer them from repeats.
pub fn render_results_csv(text: &str, xlabel: &str, ylabel: &str) -> Result<ResultsChart, String> {
    let mut reader = ReaderBuilder::new()
        .has_headers(false)
        .trim(Trim::All)
        .from_reader(text.as_bytes());
    let mut records = reader.records();
    let first = read_record(1, records.next().ok_or("empty results CSV")?)?;
    let width = first.len();
    if !(2..=4).contains(&width) {
        return Err("expected method,score[,err] or series,x,y[,err]".into());
    }
    let header = first[1].parse::<f64>().is_err();
    if header {
        for cell in &first {
            plain_label(cell, 1)?;
        }
        if first.iter().skip(2).any(|s| s.parse::<f64>().is_ok()) {
            return Err("record 1: mixed numeric values and column names".into());
        }
    }
    let role = |i: usize| {
        if header {
            first[i].to_ascii_lowercase()
        } else {
            String::new()
        }
    };
    let layout = match width {
        2 if role(0) == "x" => Layout::XY,
        2 if header
            && !matches!(
                role(0).as_str(),
                "method" | "model" | "label" | "category" | "series"
            )
            && !matches!(role(1).as_str(), "y" | "score") =>
        {
            return Err("unrecognized first record: use method,score or x,y header".into())
        }
        2 => Layout::Categories,
        3 if role(0) == "series" || role(1) == "x" => Layout::Series,
        3 if matches!(
            role(2).as_str(),
            "err" | "error" | "std" | "sd" | "se" | "stddev" | "stderr" | "sem" | "ci"
        ) =>
        {
            Layout::Categories
        }
        3 if !header || role(1) == "score" => {
            return Err("ambiguous triples: add method,score,err or series,x,y header".into())
        }
        _ => Layout::Series,
    };
    let (xi, yi) = match layout {
        Layout::Categories => (None, 1),
        Layout::XY => (Some(0), 1),
        Layout::Series => (Some(1), 2),
    };
    let column = |i: usize, default: &str| -> Result<String, String> {
        if header {
            Ok(first[i].to_owned())
        } else {
            plain_label(default.trim(), 1).map(str::to_owned)
        }
    };
    let x = xi.map(|i| column(i, xlabel)).transpose()?;
    let y = column(yi, ylabel)?;
    let error = (width > yi + 1)
        .then(|| column(yi + 1, "err"))
        .transpose()?;
    let mut series: Vec<LineSeries> = Vec::new();
    let mut indices = HashMap::new();
    let mut count = 0;
    for (i, record) in (!header)
        .then_some(Ok(first))
        .into_iter()
        .chain(records)
        .enumerate()
    {
        let row = i + 1 + usize::from(header);
        let cells = read_record(row, record)?;
        let number = |index: usize| {
            cells[index]
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| {
                    format!(
                        "record {row}, column {}: expected a finite number",
                        index + 1
                    )
                })
        };
        let name = if matches!(layout, Layout::XY) {
            ""
        } else {
            plain_label(&cells[0], row)?
        };
        let point = LinePoint {
            x: xi.map(number).transpose()?.unwrap_or_default(),
            y: number(yi)?,
            err: error.as_ref().map(|_| number(yi + 1)).transpose()?,
        };
        if let Some(e) = point.err {
            if e < 0.0 || !(point.y + e).is_finite() || !(point.y - e).is_finite() {
                return Err(format!(
                    "record {row}, column {}: invalid uncertainty",
                    yi + 2
                ));
            }
        }
        let index = *indices.entry(name.to_owned()).or_insert_with(|| {
            let lc = name.to_ascii_lowercase();
            series.push(LineSeries {
                name: name.to_owned(),
                points: Vec::new(),
                is_ours: lc.contains("ours") || lc.contains("proposed"),
                dashed: false,
            });
            series.len() - 1
        });
        series[index].points.push(point);
        count += 1;
    }
    if count < 2 {
        return Err("expected at least two result records".into());
    }
    for group in &mut series {
        group.points.sort_by(|a, b| a.x.total_cmp(&b.x));
        if group.points.windows(2).any(|p| p[0].x == p[1].x) {
            return Err("duplicate category or series/x pair: provide distinct labels or explicit aggregates".into());
        }
    }
    let first_x = series[0].points[0].x;
    let common = series
        .iter()
        .all(|s| s.points.len() == 1 && s.points[0].x == first_x);
    let fixed_x = (common && xi.is_some()).then_some(first_x);
    let tex = if common {
        let (categories, values): (Vec<_>, Vec<_>) = series
            .into_iter()
            .map(|group| {
                let p = &group.points[0];
                (group.name, BarDatum { y: p.y, err: p.err })
            })
            .unzip();
        let nonnegative = values.iter().all(|v| v.y >= v.err.unwrap_or_default());
        render_bar_chart_tex(&BarChartSpec {
            categories,
            ylabel: y.clone(),
            title: x.as_ref().map(|label| format!("{label} = {first_x}")),
            ymin: nonnegative.then_some(0.0),
            reference_line: None,
            series: vec![BarSeries {
                name: y.clone(),
                values,
                is_ours: true,
            }],
            show_values: true,
            horizontal: false,
            width_cm: None,
            height_cm: None,
            palette: None,
        })
    } else {
        render_line_chart_tex(&LineChartSpec {
            xlabel: x.clone().unwrap_or_default(),
            ylabel: y.clone(),
            title: None,
            log_x: false,
            reference_line: None,
            vertical_marker: None,
            annotations: Vec::new(),
            series,
            width_cm: None,
            height_cm: None,
            palette: None,
        })
    };
    Ok(ResultsChart {
        tex,
        kind: if common { "bar" } else { "line" },
        rows: count,
        x,
        y,
        error,
        fixed_x,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_plot_preserves_precise_values_single_point_uncertainty_and_quoted_categories() {
        let chart = render_results_csv(
            "method,loss,err\r\n\"A, small\",0.00001,0.000003\r\nB,-0.00002,0.000001",
            "x",
            "y",
        )
        .unwrap();
        assert!(chart.tex.contains("A, small"));
        assert!(
            chart.tex.contains("(0,0.00001) +- (0,0.000003)"),
            "{}",
            chart.tex
        );
        assert!(!chart.tex.contains("ymin=0"));
        let line =
            render_results_csv("series,x,y,err\nA,0.00001,1,0.3\nB,2,3,0.5", "x", "y").unwrap();
        assert!(line.tex.contains("(0.00001,1) +- (0,0.3)"));
        assert!(!line.tex.contains("fill between"));
    }

    #[test]
    fn csv_fallback_axis_titles_are_also_plain_text() {
        assert!(render_results_csv("A,1\nB,2", "x", r"$score$").is_err());
        assert!(render_results_csv("A,1,2,0\nA,2,3,0", r"\ref{trial}", "score").is_err());
        let chart = render_results_csv("A,1\nB,2", "", " score (%) ").unwrap();
        assert_eq!(chart.y, "score (%)");
    }

    #[test]
    fn csv_rejects_ambiguous_roles_multiline_commands_and_repeated_measurements() {
        for input in [
            "A,1,2\nB,1,3",
            "A,bad\nB,1\nC,2",
            "method,score,typo\nA,70,1\nB,86,2",
            "series,x,y\nA,10,74\nA,10,82",
            "method,score\nA,74\nA,82",
            "series,x,y\nA,10,74\n$\\input{file}$,10,82",
            "method,score\n\"A\nB\",12\nC,14",
        ] {
            assert!(render_results_csv(input, "x", "y").is_err(), "{input}");
        }
        let chart = render_results_csv("series,x,y\nA,12,70\nA,10,60", "x", "y").unwrap();
        assert!(chart.tex.contains("(10,60) (12,70)"));
    }
}

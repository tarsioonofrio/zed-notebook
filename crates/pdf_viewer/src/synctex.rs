use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

/// A position on a PDF page. `x` and `y` are PDF points measured from the top left
/// of the page, which is the convention `synctex` uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfPosition {
    pub page: u32,
    pub x: f32,
    pub y: f32,
    /// Width of the source line's box, or zero when the position came from a click.
    pub width: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourcePosition {
    pub path: PathBuf,
    pub line: u32,
}

/// Finds where a source line lands in the PDF. `line` is 1-based.
pub fn forward_search(source: &Path, line: u32, column: u32, pdf: &Path) -> Result<PdfPosition> {
    let input = format!("{line}:{column}:{}", source.display());
    let output = run_synctex(&["view", "-i", &input, "-o", &pdf.to_string_lossy()])?;
    parse_forward_output(&output)
}

/// Finds the source line behind a point on a PDF page. `page` is 1-based.
pub fn inverse_search(pdf: &Path, position: PdfPosition) -> Result<SourcePosition> {
    let location = inverse_search_input(pdf, position);
    let output = run_synctex(&["edit", "-o", &location])?;
    let mut position = parse_inverse_output(&output)?;
    position.path = normalize_path(&position.path);
    Ok(position)
}

fn inverse_search_input(pdf: &Path, position: PdfPosition) -> String {
    format!(
        "{}:{}:{}:{}",
        position.page,
        position.x,
        position.y,
        pdf.display()
    )
}

fn parse_forward_output(output: &str) -> Result<PdfPosition> {
    let page = field(output, "Page").context("synctex did not report a page")?;
    let x = field(output, "x").context("synctex did not report an x position")?;
    let y = field(output, "y").context("synctex did not report a y position")?;
    let width = field(output, "W").context("synctex did not report a width")?;
    Ok(PdfPosition {
        page: page.parse().context("invalid synctex page")?,
        x: x.parse().context("invalid synctex x position")?,
        y: y.parse().context("invalid synctex y position")?,
        width: width.parse().context("invalid synctex width")?,
    })
}

fn parse_inverse_output(output: &str) -> Result<SourcePosition> {
    let path = field(output, "Input").context("synctex did not report a source file")?;
    let line = field(output, "Line").context("synctex did not report a source line")?;
    Ok(SourcePosition {
        path: PathBuf::from(path),
        line: line.parse().context("invalid synctex line")?,
    })
}

// Blocking is acceptable here: both callers run this on a background executor.
#[allow(clippy::disallowed_methods)]
fn run_synctex(arguments: &[&str]) -> Result<String> {
    let output = Command::new("synctex")
        .args(arguments)
        .output()
        .context("failed to run synctex; is it installed?")?;
    if !output.status.success() {
        bail!(
            "synctex failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn field<'a>(output: &'a str, name: &str) -> Option<&'a str> {
    output.lines().find_map(|line| {
        line.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
    })
}

/// `synctex` prints paths such as `dir/./file.tex`, which should compare equal to
/// the path the editor uses.
fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_pdf_position_to_inverse_search_input() {
        let input = inverse_search_input(
            Path::new("build/document.pdf"),
            PdfPosition {
                page: 4,
                x: 12.5,
                y: 30.0,
                width: 8.0,
            },
        );

        assert_eq!(input, "4:12.5:30:build/document.pdf");
    }

    #[test]
    fn parses_forward_search_position() -> Result<()> {
        let position = parse_forward_output("Page:2\nx:123.5\ny:456.25\nW:18.75\n")?;

        assert_eq!(
            position,
            PdfPosition {
                page: 2,
                x: 123.5,
                y: 456.25,
                width: 18.75,
            }
        );
        Ok(())
    }

    #[test]
    fn parses_inverse_search_position() -> Result<()> {
        let position = parse_inverse_output("Input:src/main.tex\nLine:37\n")?;

        assert_eq!(position.path, PathBuf::from("src/main.tex"));
        assert_eq!(position.line, 37);
        Ok(())
    }

    #[test]
    fn rejects_invalid_positions_without_panicking() {
        assert!(parse_forward_output("Page:not-a-number\nx:1\ny:2\nW:3\n").is_err());
        assert!(parse_forward_output("Page:1\nx:invalid\ny:2\nW:3\n").is_err());
        assert!(parse_inverse_output("Input:src/main.tex\nLine:nope\n").is_err());
        assert!(parse_inverse_output("Line:1\n").is_err());
    }
}

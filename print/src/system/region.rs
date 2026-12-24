// SPDX-License-Identifier: MPL-2.0
//! The paper people use where this computer is, for a printer that does not
//! say which one it has.

const A4: (f32, f32) = (595.276, 841.89);
const LETTER: (f32, f32) = (612., 792.);

/// Where Letter is the usual paper.
const WITH_LETTER: [&str; 14] = [
    "BZ", "CA", "CL", "CO", "CR", "GT", "MX", "NI", "PA", "PH", "PR", "SV", "US", "VE",
];

/// Its size in points, upright.
pub(super) fn usual_paper() -> (f32, f32) {
    #[cfg(target_os = "macos")]
    {
        // An app that Finder starts has no locale in its environment.
        let told = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleLocale"])
            .stdin(std::process::Stdio::null())
            .output();
        if let Some(paper) = told
            .ok()
            .and_then(|told| paper_of(&String::from_utf8_lossy(&told.stdout)))
        {
            return paper;
        }
    }
    ["LC_ALL", "LC_PAPER", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find_map(|locale| paper_of(&locale))
        .unwrap_or(A4)
}

/// The paper of a locale such as `en_US.UTF-8`, or `en_US@rg=gbzzzz` on macOS
/// where the region was chosen apart from the language. `None`: it names no
/// region.
fn paper_of(locale: &str) -> Option<(f32, f32)> {
    let locale = locale.trim();
    let chosen = locale
        .split_once("rg=")
        .and_then(|(_, region)| region.get(..2));
    let name = locale.split(['.', '@']).next().unwrap_or_default();
    let region = chosen.or_else(|| {
        name.split(['_', '-'])
            .skip(1)
            .find(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
    })?;
    let letter = WITH_LETTER.iter().any(|r| r.eq_ignore_ascii_case(region));
    Some(if letter { LETTER } else { A4 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_paper_of_a_region() {
        for (locale, paper) in [
            ("en_US.UTF-8", Some(LETTER)),
            ("es-MX", Some(LETTER)),
            ("fr_CA@euro", Some(LETTER)),
            ("ar_AE.UTF-8", Some(A4)),
            ("zh_Hans_CN\n", Some(A4)),
            ("en_US@rg=gbzzzz", Some(A4)),
            ("en_GB@calendar=gregorian", Some(A4)),
            ("C.UTF-8", None),
            ("POSIX", None),
            ("ar", None),
            ("", None),
        ] {
            assert_eq!(paper_of(locale), paper, "{locale:?}");
        }
        assert!([A4, LETTER].contains(&usual_paper()));
    }
}

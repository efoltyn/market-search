use chrono::Datelike as _;

struct OfficialMajorReleaseSpec {
    pdf_label: &'static str,
    title: &'static str,
    time: &'static str,
    release_id: Option<u32>,
    release_url: &'static str,
}

const OFFICIAL_MAJOR_RELEASES: &[OfficialMajorReleaseSpec] = &[
    OfficialMajorReleaseSpec {
        pdf_label: "The Employment Situation",
        title: "The Employment Situation",
        time: "08:30 ET",
        release_id: None,
        release_url: "https://www.bls.gov/schedule/",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "Producer Price Indexes",
        title: "Producer Price Indexes",
        time: "08:30 ET",
        release_id: Some(46),
        release_url: "https://www.bls.gov/ppi/",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "Consumer Price Index",
        title: "Consumer Price Index",
        time: "08:30 ET",
        release_id: Some(10),
        release_url: "https://www.bls.gov/cpi/",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "Personal Income and Outlays",
        title: "Personal Income and Outlays",
        time: "08:30 ET",
        release_id: None,
        release_url: "https://www.bea.gov/news/schedule",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "Gross Domestic Product",
        title: "Gross Domestic Product",
        time: "08:30 ET",
        release_id: Some(53),
        release_url: "https://www.bea.gov/news/schedule",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "Advance Monthly Sales for Retail",
        title: "Advance Monthly Sales for Retail and Food Services",
        time: "08:30 ET",
        release_id: None,
        release_url: "https://www.census.gov/economic-indicators/calendar-listview.html",
    },
    OfficialMajorReleaseSpec {
        pdf_label: "New Residential Construction",
        title: "New Residential Construction",
        time: "08:30 ET",
        release_id: None,
        release_url: "https://www.census.gov/economic-indicators/calendar-listview.html",
    },
];

fn principal_indicators_pdf_url(year: i32) -> String {
    format!(
        "https://www.census.gov/economic-indicators/econcards/assets/pdf/censusreleaseglance_{year}.pdf"
    )
}

const PDF_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(SCHEDULE_HTTP_TIMEOUT_SECS / 3);

async fn fetch_official_major_macro(
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> Result<(Vec<MacroScheduleEvent>, Vec<MacroScheduleDay>, Vec<String>)> {
    let mut events = Vec::new();
    let mut warnings = Vec::new();
    let mut unread = false;
    let years: BTreeSet<i32> = (start_date.year()..=end_date.year()).collect();

    for year in years {
        // pdftotext is missing from most containers. The dates are published a
        // year ahead, so a copy travels with the program for when the PDF
        // cannot be read.
        // The caller gives up on this whole step after
        // SCHEDULE_HTTP_TIMEOUT_SECS, so a slow PDF has to be dropped before that.
        let live = tokio::time::timeout(
            PDF_TIMEOUT,
            fetch_principal_indicators_layout_text(year),
        )
        .await
        .unwrap_or_else(|_| {
            Err(Error::Provider(format!("no answer in {} seconds", PDF_TIMEOUT.as_secs())))
        });
        let text = match live {
            Err(err) => match built_in_major_schedule(year) {
                Some(copy) => {
                    warnings.push(format!(
                        "{year} CPI, jobs, PPI, PCE, GDP, retail sales and housing dates come from the official schedule built into this version, because the live copy could not be read ({err}). A date changed since then would not show"
                    ));
                    Ok(copy.to_string())
                }
                None => Err(err),
            },
            ok => ok,
        };
        match text {
            Ok(text) => {
                let (mut parsed, mut parse_warnings) =
                    build_official_major_events_from_text(year, &text, start_date, end_date);
                events.append(&mut parsed);
                warnings.append(&mut parse_warnings);
            }
            Err(err) => {
                unread = true;
                warnings.push(format!(
                "INCOMPLETE macro calendar: the {year} dates for CPI, jobs, PPI, PCE, GDP, retail sales and housing could not be read, so a missing release here does not mean none is due ({err}). Installing poppler (pdftotext) fixes it"
                ))
            }
        }
    }

    for year in start_date.year()..=end_date.year() {
        events.extend(build_fomc_schedule_events(year, start_date, end_date));
    }

    events.sort_by(|a, b| a.date.cmp(&b.date).then(a.title.cmp(&b.title)));
    events.dedup_by(|a, b| a.date == b.date && a.title == b.title);

    let mut macro_days_map = BTreeMap::new();
    for event in &events {
        *macro_days_map.entry(event.date.clone()).or_insert(0usize) += 1;
    }
    let macro_days = macro_days_map
        .into_iter()
        .map(|(date, release_count)| MacroScheduleDay { date, release_count })
        .collect::<Vec<_>>();

    // No events from a schedule that was read is a quiet window, not a failure.
    if events.is_empty() && unread {
        return Err(Error::Provider(warnings.join("; ")));
    }

    Ok((events, macro_days, warnings))
}

/// The seven rows `OFFICIAL_MAJOR_RELEASES` needs, copied from the schedule at
/// `principal_indicators_pdf_url`, January to December.
fn built_in_major_schedule(year: i32) -> Option<&'static str> {
    match year {
        2026 => Some(
            "The Employment Situation 9 6 6 3 8 5 2 7 4 2 6 4\n\
             Producer Price Indexes 14 12 12 14 13 11 15 13 10 15 13 15\n\
             Consumer Price Index 13 11 11 10 12 10 14 12 11 14 10 10\n\
             Personal Income and Outlays 29 26 27 30 28 25 30 26 30 29 25 23\n\
             Gross Domestic Product 29 26 27 30 28 25 30 26 30 29 25 23\n\
             Advance Monthly Sales for Retail and Food Services 15 17 16 16 14 17 16 14 16 15 17 16\n\
             New Residential Construction 21 18 17 17 19 16 17 18 17 20 18 17\n",
        ),
        2027 => Some(
            "The Employment Situation 8 5 5 2 7 4 2 6 3 8 5 3\n\
             Producer Price Indexes 14 12 12 14 13 11 15 10 10 15 12 15\n\
             Consumer Price Index 13 11 10 13 12 10 14 11 14 14 10 10\n\
             Personal Income and Outlays 28 25 31 29 27 25 29 25 30 28 24 22\n\
             Gross Domestic Product 28 25 31 29 27 25 29 25 30 28 24 22\n\
             Advance Monthly Sales for Retail and Food Services 15 17 16 16 14 16 16 16 16 15 16 15\n\
             New Residential Construction 20 18 17 20 18 17 20 17 21 19 17 16\n",
        ),
        _ => None,
    }
}

async fn fetch_principal_indicators_layout_text(year: i32) -> Result<String> {
    let url = principal_indicators_pdf_url(year);
    let resp = super::super::shared_client::GENERAL
        .get(&url)
        .send()
        .await
        .map_err(|e| Error::Provider(format!("principal indicators pdf fetch failed: {e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::Provider(format!("principal indicators pdf read failed: {e}")))?;
    if !status.is_success() {
        return Err(Error::Provider(format!(
            "principal indicators pdf fetch failed: http {status}"
        )));
    }
    pdf_bytes_to_layout_text(bytes.to_vec()).await
}

async fn pdf_bytes_to_layout_text(pdf_bytes: Vec<u8>) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut child = std::process::Command::new("pdftotext")
            .args(["-layout", "-", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| Error::Provider(format!("pdftotext launch failed: {e}")))?;

        {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| Error::Provider("pdftotext stdin unavailable".to_string()))?;
            use std::io::Write as _;
            stdin
                .write_all(&pdf_bytes)
                .map_err(|e| Error::Provider(format!("pdftotext stdin write failed: {e}")))?;
        }

        let output = child
            .wait_with_output()
            .map_err(|e| Error::Provider(format!("pdftotext wait failed: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(Error::Provider(format!(
                "pdftotext failed: {}",
                if stderr.is_empty() {
                    output.status.to_string()
                } else {
                    stderr
                }
            )));
        }
        String::from_utf8(output.stdout)
            .map_err(|e| Error::Provider(format!("pdftotext utf8 decode failed: {e}")))
    })
    .await
    .map_err(|e| Error::Provider(format!("pdftotext task failed: {e}")))?
}

fn build_official_major_events_from_text(
    year: i32,
    text: &str,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> (Vec<MacroScheduleEvent>, Vec<String>) {
    let mut events = Vec::new();
    let mut warnings = Vec::new();

    for spec in OFFICIAL_MAJOR_RELEASES {
        let Some(days) = extract_pdf_row_days(text, spec.pdf_label) else {
            warnings.push(format!(
                "official major schedule parser could not find '{}'",
                spec.title
            ));
            continue;
        };

        for (month_idx, maybe_day) in days.iter().enumerate() {
            let Some(day) = maybe_day else {
                continue;
            };
            let month = (month_idx + 1) as u32;
            let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, *day) else {
                warnings.push(format!(
                    "official major schedule parser produced invalid date for {} {year}-{month:02}-{day:02}",
                    spec.title
                ));
                continue;
            };
            if date < start_date || date > end_date {
                continue;
            }
            events.push(MacroScheduleEvent {
                date: date.to_string(),
                time: Some(spec.time.to_string()),
                title: spec.title.to_string(),
                release_id: spec.release_id,
                release_url: Some(spec.release_url.to_string()),
                source: "official".to_string(),
            });
        }
    }

    (events, warnings)
}

fn extract_pdf_row_days(text: &str, label: &str) -> Option<[Option<u32>; 12]> {
    const LOOKAHEAD_LINES: usize = 8;
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|line| line.contains(label))?;
    let mut out = [None; 12];
    let mut idx = 0usize;

    for line in lines.iter().skip(start).take(LOOKAHEAD_LINES) {
        for token in line.split_whitespace() {
            if token == "--" {
                if idx >= out.len() {
                    break;
                }
                out[idx] = None;
                idx += 1;
                continue;
            }
            if token.chars().all(|c| c.is_ascii_digit()) {
                if idx >= out.len() {
                    break;
                }
                let Ok(day) = token.parse::<u32>() else {
                    continue;
                };
                if (1..=31).contains(&day) {
                    out[idx] = Some(day);
                    idx += 1;
                }
            }
        }
        if idx >= out.len() {
            return Some(out);
        }
    }

    None
}

fn build_fomc_schedule_events(
    year: i32,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> Vec<MacroScheduleEvent> {
    let mut events = Vec::new();
    for month in 1..=12 {
        for day in 1..=31 {
            let Some(date) = chrono::NaiveDate::from_ymd_opt(year, month, day) else {
                continue;
            };
            if date < start_date || date > end_date || !is_fomc_decision_day(date) {
                continue;
            }
            events.push(MacroScheduleEvent {
                date: date.to_string(),
                time: Some("14:00 ET".to_string()),
                title: "FOMC Press Release".to_string(),
                release_id: Some(101),
                release_url: Some(
                    "https://www.federalreserve.gov/monetarypolicy/fomccalendars.htm"
                        .to_string(),
                ),
                source: "official".to_string(),
            });
        }
    }
    events
}

#[cfg(test)]
mod official_major_tests {
    use super::*;

    const SAMPLE_TEXT: &str = r#"
DEPT                   AGENCY/INDICATORS                                                     JAN       FEB       MAR         APR       MAY         JUN         JUL       AUG           SEP         OCT       NOV         DEC
     BUREAU OF LABOR STATISTICS
                The Employment Situation                                                     9         6          6          3          8           5          2          7             4          2          6           4
            .Producer Price Indexes                                                          14        12         12         14         13          11         15         13            10         15         13          15
                Consumer Price Index
                                                        (Data are for previous month)
                                                                                             13
                                                                                                   l   11         11
                                                                                                                         I 10           12          10         14         12            11         14         10          10
                   Personal Income and Outlays                                              I    29          26         I    27          30              28          25          30          26           30    I    29              25     I    23
               .Gross Domestic Product                                                           29          26              27          30              28          25          30          26          30          29              25          23
                .Advance Monthly Sales for Retail(Data are for second month previous)
                                                  and Food Services                            15
                                                                                                      I
                                                                                                        17             16
                                                                                                                              l    16         14         17          16         14             16          15         17         16
                .New Residential Construction (Data are for second month previous)             21         18          17          17         19         16          17         18             17          20         18         17
"#;

    #[test]
    fn extracts_pdf_rows_for_single_and_multiline_releases() {
        let jobs = extract_pdf_row_days(SAMPLE_TEXT, "The Employment Situation").unwrap();
        let cpi = extract_pdf_row_days(SAMPLE_TEXT, "Consumer Price Index").unwrap();
        let retail = extract_pdf_row_days(SAMPLE_TEXT, "Advance Monthly Sales for Retail").unwrap();

        assert_eq!(jobs[0], Some(9));
        assert_eq!(jobs[2], Some(6));
        assert_eq!(jobs[11], Some(4));

        assert_eq!(cpi[0], Some(13));
        assert_eq!(cpi[5], Some(10));
        assert_eq!(cpi[11], Some(10));

        assert_eq!(retail[0], Some(15));
        assert_eq!(retail[5], Some(17));
        assert_eq!(retail[11], Some(16));
    }

    #[test]
    fn the_built_in_schedule_reads_like_the_pdf() {
        for (year, cpi, jobs) in [
            (2026, "2026-12-10", "2026-12-04"),
            (2027, "2027-01-13", "2027-12-03"),
        ] {
            let day = |m, d| chrono::NaiveDate::from_ymd_opt(year, m, d).unwrap();
            let text = built_in_major_schedule(year).unwrap();
            let (events, warnings) =
                build_official_major_events_from_text(year, text, day(1, 1), day(12, 31));
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(events.len(), 7 * 12);
            assert!(events.iter().any(|e| e.title == "Consumer Price Index" && e.date == cpi));
            assert!(events.iter().any(|e| e.title == "The Employment Situation" && e.date == jobs));
            // Every date is a weekday, which a shifted column would break.
            for e in &events {
                let d = chrono::NaiveDate::parse_from_str(&e.date, "%Y-%m-%d").unwrap();
                assert!(d.weekday().num_days_from_monday() < 5, "{} {}", e.title, e.date);
            }
        }
    }

    #[test]
    fn builds_filtered_events_and_injects_fomc_dates() {
        let start = chrono::NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let end = chrono::NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let (mut events, warnings) =
            build_official_major_events_from_text(2026, SAMPLE_TEXT, start, end);
        events.extend(build_fomc_schedule_events(2026, start, end));
        events.sort_by(|a, b| a.title.cmp(&b.title));

        assert!(warnings.is_empty());
        assert!(events.iter().any(|e| e.title == "Consumer Price Index" && e.date == "2026-03-11"));
        assert!(events.iter().any(|e| e.title == "The Employment Situation" && e.date == "2026-03-06"));
        assert!(events.iter().any(|e| e.title == "FOMC Press Release" && e.date == "2026-03-18"));
    }
}

use super::*;
use liftgate_display_format::format_elapsed_ms;

pub(super) fn draw_auto_update_manager(frame: &mut Frame<'_>, app: &AutoUpdateManagerApp) {
    let root = centered_rect(108, 30, frame.area());
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(10),
            Constraint::Length(8),
            Constraint::Length(2),
        ])
        .split(root);

    let spin = BRAILLE_SPINNER
        .get((app.anim_tick / 2) % BRAILLE_SPINNER.len())
        .copied()
        .unwrap_or("⠋");

    if let Some(&header_area) = sections.first() {
        let daemon_badge = if app.daemon_running {
            Span::styled(
                format!(
                    " ● DAEMON ONLINE{} ",
                    app.daemon_pid
                        .map_or_else(String::new, |p| format!(" (PID {p})"))
                ),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " ○ DAEMON OFFLINE (start with `lg up`) ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let gate_badge = if app.idle_ready {
            Span::styled(
                " ● SESSION GATE: IDLE (0 active sessions — auto-checks ready) ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            let why = app.busy_reason.as_deref().unwrap_or("active session");
            Span::styled(
                format!(" ⏸ SESSION GATE: BUSY ({why} — checks paused) "),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        };

        let enabled_cnt = app.rows.iter().filter(|r| r.enabled).count();
        let interval_txt = format_interval_mins(app.interval_mins);
        let header_lines = vec![
            Line::from(vec![daemon_badge, Span::raw("  "), gate_badge]),
            Line::from(vec![
                Span::styled(" Check Interval: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("Every {interval_txt}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ([-/+] adjust)", Style::default().fg(Color::DarkGray)),
                Span::styled("   Enabled: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{enabled_cnt} / {}", app.rows.len()),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "   Policy: Checks & updates ONLY run when zero sessions are active",
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
        ];
        let header = Paragraph::new(header_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Line::from(vec![
                    Span::styled(
                        " LIFTGATE · AUTO-UPDATE MANAGER ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("v{} ", app.lg_version),
                        Style::default().fg(Color::DarkGray),
                    ),
                ])),
        );
        frame.render_widget(header, header_area);
    }

    if let Some(&table_area) = sections.get(1) {
        let now = now_unix_ms();
        let table_rows: Vec<Row<'_>> = app
            .rows
            .iter()
            .enumerate()
            .map(|(idx, row)| {
                let default_tag = if row.target.default_enabled() {
                    " (default: on)"
                } else {
                    " (default: off)"
                };
                let switch_cell = if row.enabled {
                    Cell::from(Line::from(vec![
                        Span::styled(
                            "● ON ",
                            Style::default()
                                .fg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(default_tag, Style::default().fg(Color::DarkGray)),
                    ]))
                } else {
                    Cell::from(Line::from(vec![
                        Span::styled("○ OFF", Style::default().fg(Color::DarkGray)),
                        Span::styled(default_tag, Style::default().fg(Color::DarkGray)),
                    ]))
                };

                let installed_cell = match &row.installed_version {
                    Some(v) => Cell::from(format!("v{v}")).style(Style::default().fg(Color::White)),
                    None if app.probing => Cell::from(format!("{spin} probing…"))
                        .style(Style::default().fg(Color::DarkGray)),
                    None if row.binary_path.is_some() => {
                        Cell::from("installed").style(Style::default().fg(Color::Gray))
                    }
                    None => Cell::from("— missing").style(Style::default().fg(Color::DarkGray)),
                };

                let last_check = row
                    .last_check_unix_ms
                    .map_or_else(|| "never".to_owned(), |ts| format_elapsed_ms(ts, now));

                let is_busy_target = app.running_target.is_some_and(|(t, _)| t == row.target)
                    || (app.running_batch && row.enabled);
                let (status_txt, status_col) = if is_busy_target {
                    let verb = match app.running_target {
                        Some((_, true)) => "checking…",
                        _ => "updating…",
                    };
                    (format!("{spin} {verb}"), Color::Cyan)
                } else {
                    format_target_status_badge(row)
                };

                Row::new(vec![
                    Cell::from(format!("{}", idx + 1)).style(Style::default().fg(Color::DarkGray)),
                    Cell::from(row.target.display_name()).style(
                        Style::default()
                            .fg(if row.enabled {
                                Color::White
                            } else {
                                Color::Gray
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                    switch_cell,
                    installed_cell,
                    Cell::from(last_check).style(Style::default().fg(Color::Gray)),
                    Cell::from(status_txt).style(Style::default().fg(status_col)),
                ])
            })
            .collect();

        let mut tstate = TableState::default();
        if !app.rows.is_empty() {
            tstate.select(Some(app.selected.min(app.rows.len().saturating_sub(1))));
        }
        let table = Table::new(
            table_rows,
            [
                Constraint::Length(3),
                Constraint::Length(25),
                Constraint::Length(21),
                Constraint::Length(14),
                Constraint::Length(13),
                Constraint::Min(24),
            ],
        )
        .header(
            Row::new(vec![
                "#",
                "Component",
                "Idle Auto-Update",
                "Installed",
                "Last Check",
                "Status / Latest",
            ])
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::Rgb(24, 38, 58))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ")
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    " Managed Components (Space/Enter to toggle ON/OFF) ",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
        );
        frame.render_stateful_widget(table, table_area, &mut tstate);
    }

    if let Some(&detail_area) = sections.get(2)
        && let Some(sel) = app.rows.get(app.selected)
    {
        let now = now_unix_ms();
        let bin_str = sel.binary_path.as_deref().unwrap_or("not detected on PATH");
        let last_upgrade = match (
            &sel.last_updated_from,
            &sel.last_updated_to,
            sel.last_update_unix_ms,
        ) {
            (Some(from), Some(to), Some(ts)) => {
                format!("v{from} -> v{to} ({})", format_elapsed_ms(ts, now))
            }
            (_, Some(to), Some(ts)) => {
                format!("-> v{to} ({})", format_elapsed_ms(ts, now))
            }
            _ => "none recorded yet".to_owned(),
        };
        let note_str = sel
            .note
            .as_deref()
            .unwrap_or("No checks recorded yet; daemon checks automatically when idle.");
        let default_desc = if sel.target.default_enabled() {
            "Enabled by default"
        } else {
            "Disabled by default (opt-in harness management)"
        };

        let detail_lines = vec![
            Line::from(vec![
                Span::styled(" Executable: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    single_line_clean(bin_str, 86),
                    Style::default().fg(Color::White),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Strategy:   ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    sel.target.strategy_summary(),
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled("   ·   ", Style::default().fg(Color::DarkGray)),
                Span::styled(default_desc, Style::default().fg(Color::Gray)),
            ]),
            Line::from(vec![
                Span::styled(" Last Apply: ", Style::default().fg(Color::DarkGray)),
                Span::styled(last_upgrade, Style::default().fg(Color::Green)),
            ]),
            Line::from(vec![
                Span::styled(" Detail:     ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    single_line_clean(note_str, 86),
                    Style::default().fg(Color::Gray),
                ),
            ]),
        ];
        let inspector = Paragraph::new(detail_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .title(Span::styled(
                        format!(" Selected · {} ", sel.target.display_name()),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
            );
        frame.render_widget(inspector, detail_area);
    }

    if let Some(&footer_area) = sections.get(3) {
        let line = if let Some((msg, ok, _)) = &app.toast {
            let (glyph, col) = if *ok {
                ("✓ ", Color::Green)
            } else {
                ("⚠ ", Color::Yellow)
            };
            Line::from(vec![
                Span::styled(glyph, Style::default().fg(col).add_modifier(Modifier::BOLD)),
                Span::styled(msg.as_str(), Style::default().fg(col)),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    " ↑↓/jk ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Select  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "Space/Enter ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Toggle  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "[-/+] ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Interval  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "c ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Check  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "u/U ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Update Target/All  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "a/d ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("All/Defaults  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "? ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Help  ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "q/Esc ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("Quit", Style::default().fg(Color::DarkGray)),
            ])
        };
        let footer = Paragraph::new(line).alignment(Alignment::Center);
        frame.render_widget(footer, footer_area);
    }

    if app.show_help {
        draw_auto_update_help_modal(frame);
    }
}

fn draw_auto_update_help_modal(frame: &mut Frame<'_>) {
    let area = centered_rect(68, 17, frame.area());
    frame.render_widget(Clear, area);
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  ↑ / ↓ or k / j   ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Select component (or press 1..8)"),
        ]),
        Line::from(vec![
            Span::styled(
                "  Space / Enter    ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Toggle idle auto-update ON / OFF"),
        ]),
        Line::from(vec![
            Span::styled(
                "  [ / ] or - / +   ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Adjust periodic idle check interval (5m..24h)"),
        ]),
        Line::from(vec![
            Span::styled(
                "  c                ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Check selected component version now"),
        ]),
        Line::from(vec![
            Span::styled(
                "  u                ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Check & update selected component now"),
        ]),
        Line::from(vec![
            Span::styled(
                "  U                ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Check & update all enabled components now"),
        ]),
        Line::from(vec![
            Span::styled(
                "  a / d            ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Enable all / Reset defaults (lg & agy ON)"),
        ]),
        Line::from(vec![
            Span::styled(
                "  r                ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Re-probe installed binaries & daemon status"),
        ]),
        Line::from(vec![
            Span::styled(
                "  q / Esc / ?      ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Close help / Exit Auto-Update Manager"),
        ]),
    ];
    let modal = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Cyan))
            .title(Span::styled(
                " Auto-Update Manager Shortcuts ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(modal, area);
}

fn centered_rect(max_width: u16, max_height: u16, area: Rect) -> Rect {
    let width = area.width.min(max_width);
    let height = area.height.min(max_height);
    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height) / 2);
    Rect::new(x, y, width, height)
}

fn format_interval_mins(mins: u64) -> String {
    if mins >= 60 && mins.is_multiple_of(60) {
        format!("{}h", mins / 60)
    } else {
        format!("{mins}m")
    }
}

fn single_line_clean(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn format_target_status_badge(row: &AutoUpdateTargetTelemetry) -> (String, Color) {
    match row.last_status {
        AutoUpdateLastOutcome::UpToDate => ("✓ up to date".to_owned(), Color::Green),
        AutoUpdateLastOutcome::UpdateAvailable => (
            row.latest_seen_version.as_deref().map_or_else(
                || "↑ update available".to_owned(),
                |v| format!("↑ v{v} available"),
            ),
            Color::Yellow,
        ),
        AutoUpdateLastOutcome::Updated => (
            match (&row.last_updated_from, &row.last_updated_to) {
                (Some(f), Some(t)) => format!("✓ updated v{f} -> v{t}"),
                (_, Some(t)) => format!("✓ updated -> v{t}"),
                _ => "✓ updated".to_owned(),
            },
            Color::Green,
        ),
        AutoUpdateLastOutcome::DeferredBusy => {
            ("⏸ deferred (session active)".to_owned(), Color::Yellow)
        }
        AutoUpdateLastOutcome::NotInstalled => ("— not installed".to_owned(), Color::DarkGray),
        AutoUpdateLastOutcome::Skipped => ("· skipped".to_owned(), Color::DarkGray),
        AutoUpdateLastOutcome::Failed => (
            row.note.as_deref().map_or_else(
                || "✗ failed".to_owned(),
                |n| format!("✗ {}", single_line_clean(n, 28)),
            ),
            Color::Red,
        ),
        AutoUpdateLastOutcome::NeverChecked | AutoUpdateLastOutcome::Unknown => {
            if row.binary_path.is_none() && row.installed_version.is_none() {
                ("— not installed".to_owned(), Color::DarkGray)
            } else if row.enabled {
                ("· awaiting idle check".to_owned(), Color::Gray)
            } else {
                ("· auto-update off".to_owned(), Color::DarkGray)
            }
        }
    }
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

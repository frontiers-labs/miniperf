use std::{collections::BTreeMap, ops::Range};

use gpui::{HighlightStyle, Hsla, StyledText, rgb};

use super::*;

// One entry per instruction. Optimized code can revisit the same source
// line repeatedly, interleaved with unmapped and inlined instructions.
fn links(lines: impl Iterator<Item = Option<usize>>, count: usize) -> Vec<Option<usize>> {
    lines
        .map(|line| line.filter(|n| (1..=count).contains(n)))
        .collect()
}

fn mappings(tab: &SourceTab) -> Vec<Option<usize>> {
    let active = tab.hovered_line.or(tab.pinned_line);
    let instructions = tab.asm.iter().flat_map(|listing| &listing.instructions);
    let doc = tab.document.as_ref();
    links(
        instructions.map(|instruction| {
            active
                .filter(|n| instruction.also_at.contains(n))
                .or_else(|| doc.and_then(|doc| instruction.line_in(&doc.path)))
        }),
        doc.map_or(0, |doc| doc.lines.len()),
    )
}

fn target_row(from_assembly: bool, line: usize, mapped: &[Option<usize>]) -> Option<usize> {
    if from_assembly {
        line.checked_sub(1)
    } else {
        mapped.iter().position(|&n| n == Some(line))
    }
}

fn pin(current: Option<usize>, line: usize) -> Option<usize> {
    (current != Some(line)).then_some(line)
}

pub(super) fn scroll_to_function(tab: &SourceTab) {
    let hottest = tab.asm.as_ref().and_then(|listing| {
        listing
            .line_samples
            .iter()
            .filter(|(_, count)| **count > 0)
            .max_by_key(|(_, count)| *count)
            .map(|(line, _)| *line)
    });
    if let Some(line) = tab
        .pinned_line
        .or(hottest)
        .or_else(|| tab.document.as_ref().map(|doc| doc.focus_line))
    {
        tab.scroll
            .scroll_to_item(line.saturating_sub(1), ScrollStrategy::Center);
        if let Some(index) = target_row(false, line, &mappings(tab)) {
            tab.assembly_scroll
                .scroll_to_item(index, ScrollStrategy::Center);
        }
    }
}

fn mapping_color(line: usize) -> u32 {
    const COLORS: [u32; 8] = [
        0x51afff, 0xf5c245, 0xac86ff, 0x45d9ae, 0xf780ac, 0x77c5d5, 0xf3955c, 0x9aca66,
    ];
    COLORS[line % COLORS.len()]
}

fn heat(count: u64, max: u64) -> f32 {
    if count == 0 {
        0.0
    } else {
        0.09 + 0.42 * count as f32 / max.max(1) as f32
    }
}

fn count_cell(count: u64, maximum: u64, theme: &Theme) -> gpui::Div {
    let warm: Hsla = rgb(0xee852f).into();
    div()
        .w(px(52.0))
        .h_full()
        .flex_none()
        .px(px(5.0))
        .text_size(px(11.0))
        .text_right()
        .text_color(theme.foreground)
        .when(count > 0, |el| {
            el.bg(warm.opacity(heat(count, maximum)))
                .child(format_count(count as f64))
        })
}

fn syntax_spans(
    text: &str,
    assembly: bool,
    dark: bool,
    block_comment: &mut bool,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let palette: [Hsla; 7] = if dark {
        [
            0x9ba9b7, 0xe49ed1, 0xa0d2a1, 0x8fc7ff, 0xe7bc8e, 0xc0cad4, 0xc2b0f0,
        ]
    } else {
        [
            0x68717d, 0x9c257d, 0x247248, 0x165da9, 0x925019, 0x52616b, 0x6d48a8,
        ]
    }
    .map(|color| rgb(color).into());
    let mut spans: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut offset = 0;
    let mut first_word = true;
    while offset < text.len() {
        let tail = &text[offset..];
        let start = offset;
        let character = tail.chars().next().unwrap_or_default();
        let category;
        if *block_comment {
            let length = tail.find("*/").map_or(tail.len(), |end| end + 2);
            *block_comment = !tail.contains("*/");
            offset += length;
            category = Some(0);
        } else if tail.starts_with("//") || (assembly && character == '#') {
            offset = text.len();
            category = Some(0);
        } else if let Some(comment) = tail.strip_prefix("/*") {
            let end = comment.find("*/").map(|end| end + 4);
            *block_comment = end.is_none();
            offset += end.unwrap_or(tail.len());
            category = Some(0);
        } else if character == '"' || (character == '\'' && tail[1..].contains('\'')) {
            offset += character.len_utf8();
            let mut escaped = false;
            for next in text[offset..].chars() {
                offset += next.len_utf8();
                if next == character && !escaped {
                    break;
                }
                escaped = next == '\\' && !escaped;
            }
            category = Some(2);
        } else if character.is_ascii_digit() || (assembly && matches!(character, '%' | '$')) {
            offset += character.len_utf8();
            for next in text[offset..].chars() {
                if !next.is_ascii_alphanumeric() && !matches!(next, '_' | '.') {
                    break;
                }
                offset += next.len_utf8();
            }
            category = Some(4);
        } else if character.is_alphabetic() || character == '_' {
            offset += character.len_utf8();
            for next in text[offset..].chars() {
                if !next.is_alphanumeric() && next != '_' {
                    break;
                }
                offset += next.len_utf8();
            }
            let word = &text[start..offset];
            category = if (assembly && first_word)
                || matches!(
                    word,
                    "fn" | "let"
                        | "mut"
                        | "pub"
                        | "use"
                        | "mod"
                        | "impl"
                        | "struct"
                        | "enum"
                        | "trait"
                        | "match"
                        | "if"
                        | "else"
                        | "for"
                        | "while"
                        | "loop"
                        | "return"
                        | "const"
                        | "static"
                        | "unsafe"
                        | "extern"
                        | "as"
                        | "in"
                        | "where"
                        | "move"
                        | "async"
                        | "await"
                        | "int"
                        | "void"
                        | "char"
                        | "float"
                        | "double"
                        | "long"
                        | "short"
                        | "unsigned"
                        | "signed"
                        | "class"
                        | "namespace"
                        | "template"
                        | "typename"
                        | "auto"
                        | "bool"
                        | "switch"
                        | "case"
                        | "break"
                        | "continue"
                        | "include"
                        | "define"
                        | "import"
                        | "export"
                        | "function"
                        | "var"
                        | "new"
                        | "type"
                        | "interface"
                        | "default"
                        | "this"
                ) {
                Some(1)
            } else if assembly {
                Some(6)
            } else if matches!(word, "true" | "false" | "NULL" | "nullptr" | "None") {
                Some(4)
            } else if text[offset..].trim_start().starts_with('(')
                || word.chars().next().is_some_and(char::is_uppercase)
            {
                Some(3)
            } else {
                None
            };
            first_word = false;
        } else {
            offset += character.len_utf8();
            category = if character.is_ascii_punctuation() {
                Some(5)
            } else {
                None
            };
        }
        if let Some(category) = category {
            spans.push((start..offset, palette[category].into()));
        }
    }
    spans
}

fn syntax(text: String, assembly: bool, dark: bool, block_comment: &mut bool) -> StyledText {
    let spans = syntax_spans(&text, assembly, dark, block_comment);
    StyledText::new(text).with_highlights(spans)
}

impl ShellView {
    pub(super) fn render_source_tab(
        &self,
        tab: &SourceTab,
        source_ix: usize,
        session: &Arc<ShellSession>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let frame = tab.frame_id.and_then(|id| session.profile.frames.get(id));
        let selected_function = tab
            .function_row
            .and_then(|row| tab.asm.as_ref()?.instructions.get(row)?.function.as_deref());
        let title = selected_function
            .or_else(|| frame.map(|f| f.friendly_name.as_str()))
            .unwrap_or(&tab.title);
        let mut functions: Vec<_> = session
            .profile
            .frames
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                let Some(frame) = frame else {
                    return false;
                };
                if let Some(file) = &frame.file {
                    candidate.file.as_ref() == Some(file)
                } else {
                    candidate.name == frame.name && candidate.module == frame.module
                }
            })
            .map(|(id, frame)| (Some(id), None, frame.friendly_name.clone()))
            .collect();
        if session.code.is_some()
            && let Some(listing) = &tab.asm
        {
            functions.clear();
            let mut last = None;
            for (index, ins) in listing.instructions.iter().enumerate() {
                if let Some(name) = &ins.function
                    && last != Some((ins.module_id, name))
                {
                    last = Some((ins.module_id, name));
                    functions.push((
                        None,
                        Some(index),
                        format!("{} · #{} 0x{:x}", name, ins.module_id, ins.address),
                    ));
                }
            }
        }
        let function_ids: Vec<_> = functions
            .iter()
            .map(|(id, index, _)| (*id, *index))
            .collect();
        let line_count = tab
            .document
            .as_ref()
            .map_or(0, |document| document.lines.len());
        let inspector_visible = frame.is_some()
            && if self.wide_inspector {
                self.inspector_open
            } else {
                self.narrow_inspector_open
            };
        let pane_header = |title: &'static str| {
            div()
                .h(px(36.0))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .text_size(px(12.0))
                .border_b_1()
                .border_color(theme.border)
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
        };
        let assembly_header = pane_header("Assembly")
            .when(functions.len() > 1, |el| {
                el.child(
                    div().flex_1().min_w(px(0.0)).child(
                        dropdown_menu(
                            ("source-function", source_ix),
                            div()
                                .flex()
                                .items_center()
                                .flex_1()
                                .min_w(px(0.0))
                                .h(px(24.0))
                                .px(px(4.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(theme.input)
                                .cursor_pointer()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .child(title.to_owned()),
                                )
                                .child(icon(Icon::ChevronDown).size(px(12.0))),
                            tab.function_menu_open,
                        )
                        .items(
                            functions
                                .into_iter()
                                .map(|(id, _, name)| {
                                    DropdownItem::new(name)
                                        .checked(id.is_some() && id == tab.frame_id)
                                })
                                .collect(),
                        )
                        .on_toggle(cx.processor(move |this, open: bool, _, cx| {
                            if let Some(tab) = this.workspace.sources_mut().nth(source_ix) {
                                tab.function_menu_open = open;
                            }
                            cx.notify();
                        }))
                        .on_select(cx.processor(
                            move |this, index: usize, _, cx| {
                                if let Some((Some(frame_id), None)) = function_ids.get(index) {
                                    this.open_source_tab(*frame_id, cx);
                                } else if let Some((_, Some(row))) = function_ids.get(index)
                                    && let Some(tab) = this.workspace.sources_mut().nth(source_ix)
                                {
                                    tab.function_menu_open = false;
                                    tab.function_row = Some(*row);
                                    let Some(listing) = &tab.asm else { return };
                                    let ins = &listing.instructions[*row];
                                    tab.frame_id = this.session.as_ref().and_then(|session| {
                                        let code = session.code.as_ref()?;
                                        session
                                            .profile
                                            .frames
                                            .iter()
                                            .find(|frame| {
                                                frame
                                                    .module
                                                    .as_ref()
                                                    .and_then(|m| code.modules.get(m))
                                                    == Some(&ins.module_id)
                                                    && ins.function.as_deref() == Some(&frame.name)
                                            })
                                            .map(|f| f.id)
                                    });
                                    this.selected_frame = tab.frame_id;
                                    tab.pinned_line = listing.instructions[*row..]
                                        .iter()
                                        .take_while(|i| {
                                            i.module_id == ins.module_id
                                                && i.function == ins.function
                                        })
                                        .find_map(|i| i.line_in(&tab.document.as_ref()?.path));
                                    source_view::scroll_to_function(tab);
                                    tab.assembly_scroll
                                        .scroll_to_item(*row, ScrollStrategy::Center);
                                    cx.notify();
                                }
                            },
                        )),
                    ),
                )
            })
            .when(tab.asm.is_some(), |el| {
                el.child(
                    div()
                        .ml_auto()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{}{} {}",
                            if session.code.is_some() && tab.document.is_some() {
                                "File · "
                            } else {
                                ""
                            },
                            tab.asm.as_ref().map_or(0, |listing| if tab.show_misses {
                                listing.total_llc_misses
                            } else {
                                listing.total_samples
                            }),
                            if tab.show_misses {
                                "LLC misses"
                            } else {
                                "samples"
                            }
                        )),
                )
            })
            .when(frame.is_some(), |el| {
                el.child(
                    button(("source-inspector", source_ix))
                        .icon(if inspector_visible {
                            Icon::PanelRightClose
                        } else {
                            Icon::PanelRightOpen
                        })
                        .radius(4.0)
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::IconXs)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.wide_inspector {
                                this.inspector_open = !this.inspector_open;
                            } else {
                                this.narrow_inspector_open = !this.narrow_inspector_open;
                            }
                            cx.notify();
                        })),
                )
            });
        let headers =
            div()
                .flex()
                .flex_none()
                .child(
                    pane_header("Source")
                        .flex_1()
                        .min_w(px(0.0))
                        .border_r_1()
                        .border_color(theme.border)
                        .child(
                            button(("mapping-toggle", source_ix))
                                .size(ButtonSize::Xs)
                                .label("Mappings")
                                .variant(if tab.show_mappings {
                                    ButtonVariant::Secondary
                                } else {
                                    ButtonVariant::Ghost
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(tab) = this.workspace.sources_mut().nth(source_ix) {
                                        tab.show_mappings = !tab.show_mappings;
                                        cx.notify();
                                    }
                                })),
                        )
                        .children(["Samples", "LLC misses"].into_iter().enumerate().map(
                            |(i, name)| {
                                button(("source-metric", i))
                                    .size(ButtonSize::Xs)
                                    .label(name)
                                    .variant(if tab.show_misses == (i == 1) {
                                        ButtonVariant::Secondary
                                    } else {
                                        ButtonVariant::Ghost
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(tab) =
                                            this.workspace.sources_mut().nth(source_ix)
                                        {
                                            tab.show_misses = i == 1;
                                            cx.notify();
                                        }
                                    }))
                            },
                        ))
                        .when_some(
                            tab.document
                                .as_ref()
                                .and_then(|d| session.code.as_ref()?.files.get(&d.path))
                                .filter(|f| f.captured),
                            |el, file| {
                                let label = match file.verification.as_str() {
                                    "mismatch" => "Source mismatch",
                                    "verified" => "Verified",
                                    _ => "Unverified",
                                };
                                el.child(div().text_color(theme.muted_foreground).child(label))
                            },
                        )
                        .when(line_count > 0, |el| {
                            el.child(
                                div()
                                    .ml_auto()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{line_count} lines")),
                            )
                        }),
                )
                .child(assembly_header.flex_1().min_w(px(0.0)));
        let lines = Arc::new(
            tab.document
                .as_ref()
                .map(|document| document.lines.clone())
                .unwrap_or_default(),
        );
        let mut block_comment = false;
        let source_spans: Arc<Vec<_>> = Arc::new(
            lines
                .iter()
                .map(|line| syntax_spans(line, false, theme.dark, &mut block_comment))
                .collect(),
        );
        let source_error = tab
            .document
            .as_ref()
            .and_then(|document| document.error.clone())
            .unwrap_or_else(|| format!("Source unavailable for {title}."));
        let asm_error = tab.asm_error.clone().unwrap_or_else(|| {
            if tab.asm.is_none() {
                "Loading disassembly…".to_owned()
            } else if frame.is_none() {
                "No assembly mapped to this definition.".to_owned()
            } else {
                format!("No native assembly recorded for {title}.")
            }
        });
        let listing = tab.asm.clone();
        let show_misses = tab.show_misses;
        let show_mappings = tab.show_mappings;
        let mapped = Arc::new(mappings(tab));
        let mut line_counts = BTreeMap::<usize, u64>::new();
        let mut maximum = 0;
        let mut maximum_line = 0;
        if let Some(listing) = &listing {
            if show_misses {
                for (instruction, line) in listing.instructions.iter().zip(mapped.iter()) {
                    maximum = maximum.max(instruction.llc_misses);
                    if let Some(line) = line {
                        let count = line_counts.entry(*line).or_default();
                        *count = count.saturating_add(instruction.llc_misses);
                        maximum_line = maximum_line.max(*count);
                    }
                }
            } else {
                line_counts.clone_from(&listing.line_samples);
                maximum_line = listing.max_line_samples;
                maximum = listing.max_instruction_samples;
            }
        }
        let line_counts = Arc::new(line_counts);
        let selected = tab.pinned_line;
        let hovered = tab.hovered_line;
        let entity = cx.entity();
        let pane = |assembly: bool| {
            let scroll = if assembly {
                tab.assembly_scroll.clone()
            } else {
                tab.scroll.clone()
            };
            let horizontal = if assembly {
                tab.assembly_horizontal.clone()
            } else {
                tab.source_horizontal.clone()
            };
            let error = if assembly {
                asm_error.clone()
            } else {
                source_error.clone()
            };
            let rows = if assembly { mapped.len() } else { lines.len() };
            let key = if assembly { "assembly" } else { "source" };
            let lines = lines.clone();
            let source_spans = source_spans.clone();
            let mapped = mapped.clone();
            let listing = listing.clone();
            let line_counts = line_counts.clone();
            let entity = entity.clone();
            let columns = if assembly {
                listing
                    .iter()
                    .flat_map(|l| &l.instructions)
                    .map(|ins| ins.text.chars().count())
                    .max()
            } else {
                lines.iter().map(|line| line.chars().count()).max()
            }
            .unwrap_or(0);
            let gutter = if assembly { 184.0 } else { 124.0 };
            uniform_list((key, source_ix), rows.max(1), move |range, window, cx| {
                let theme = cx.theme().clone();
                let mut run = window.text_style().to_run(1);
                run.font.family = theme.font_mono.clone();
                let width = window
                    .text_system()
                    .shape_line("M".into(), px(12.0), &[run], None)
                    .width
                    * columns as f32
                    + px(gutter);
                range
                    .map(|index| {
                        let instruction = if assembly {
                            listing
                                .as_ref()
                                .and_then(|listing| listing.instructions.get(index))
                        } else {
                            None
                        };
                        let line = if assembly {
                            mapped.get(index).copied().flatten()
                        } else {
                            lines.get(index).map(|_| index + 1)
                        };
                        let correlated = line.is_some_and(|n| line_counts.contains_key(&n));
                        let tint: Hsla = rgb(mapping_color(line.unwrap_or_default())).into();
                        let pinned = line.is_some() && selected == line;
                        let focused = line.is_some() && hovered == line;
                        let alpha = if focused {
                            0.39
                        } else if pinned {
                            0.29
                        } else if correlated && show_mappings {
                            0.115
                        } else {
                            0.0
                        };
                        let mut content = div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h_full()
                            .w(width)
                            .min_w(gpui::relative(1.))
                            .gap(px(8.0))
                            .whitespace_nowrap();
                        if let Some(ins) = instruction {
                            content = content
                                .child(count_cell(
                                    if show_misses {
                                        ins.llc_misses
                                    } else {
                                        ins.samples
                                    },
                                    maximum,
                                    &theme,
                                ))
                                .child(
                                    div()
                                        .w(px(100.))
                                        .flex_none()
                                        .text_size(px(11.))
                                        .text_right()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{:x}", ins.address)),
                                )
                                .child(syntax(ins.text.clone(), true, theme.dark, &mut false));
                        } else if !assembly && let Some(text) = lines.get(index) {
                            content = content
                                .child(count_cell(
                                    *line_counts.get(&(index + 1)).unwrap_or(&0),
                                    maximum_line,
                                    &theme,
                                ))
                                .child(
                                    div()
                                        .w(px(38.))
                                        .flex_none()
                                        .text_size(px(11.))
                                        .text_right()
                                        .text_color(theme.muted_foreground)
                                        .child((index + 1).to_string()),
                                )
                                .child(
                                    StyledText::new(text.clone())
                                        .with_highlights(source_spans[index].clone()),
                                );
                        } else {
                            content = content
                                .px(px(10.))
                                .text_color(theme.muted_foreground)
                                .child(error.clone());
                        }
                        let click = entity.clone();
                        let hover = entity.clone();
                        div()
                            .id((key, index))
                            .w_full()
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .text_size(px(12.))
                            .font_family(theme.font_mono.clone())
                            .border_l_2()
                            .border_color(tint.opacity(if pinned { 1. } else { 0. }))
                            .bg(tint.opacity(alpha))
                            .when_some(instruction, |el, ins| {
                                let mut details = format!(
                                    "{} samples · {} LLC misses",
                                    ins.samples, ins.llc_misses
                                );
                                if let Some(function) = &ins.function {
                                    details.push_str(&format!(
                                        "\nModule #{} · {function}",
                                        ins.module_id
                                    ));
                                }
                                if let Some(source) = ins.source() {
                                    let label = if source.inline_callsite {
                                        "Inlined at"
                                    } else {
                                        "Source"
                                    };
                                    details.push_str(&format!(
                                        "\n{label} {}:{}",
                                        source.location.path.display(),
                                        source.location.line
                                    ));
                                }
                                el.tooltip(ui::tooltip::text_tooltip(details))
                            })
                            .when_some(line, |el, line| {
                                let destination = if assembly {
                                    target_row(true, line, &mapped)
                                } else {
                                    None
                                };
                                el.cursor_pointer()
                                    .on_hover(move |inside, _, cx| {
                                        hover.update(cx, |this, cx| {
                                            if let Some(tab) =
                                                this.workspace.sources_mut().nth(source_ix)
                                            {
                                                let next = if *inside {
                                                    Some(line)
                                                } else if tab.hovered_line == Some(line) {
                                                    None
                                                } else {
                                                    return;
                                                };
                                                if next != tab.hovered_line {
                                                    tab.hovered_line = next;
                                                    cx.notify();
                                                }
                                            }
                                        })
                                    })
                                    .on_click(move |_, _, cx| {
                                        click.update(cx, |this, cx| {
                                            if let Some(tab) =
                                                this.workspace.sources_mut().nth(source_ix)
                                            {
                                                tab.pinned_line = pin(tab.pinned_line, line);
                                                if tab.pinned_line.is_some() {
                                                    if let Some(row) = destination {
                                                        tab.scroll.scroll_to_item(
                                                            row,
                                                            ScrollStrategy::Center,
                                                        );
                                                    } else if let Some(row) =
                                                        target_row(false, line, &mappings(tab))
                                                    {
                                                        tab.assembly_scroll.scroll_to_item(
                                                            row,
                                                            ScrollStrategy::Center,
                                                        );
                                                    }
                                                }
                                                cx.notify();
                                            }
                                        })
                                    })
                            })
                            .child(
                                div()
                                    .id(("horizontal", index))
                                    .size_full()
                                    .flex()
                                    .overflow_x_scroll()
                                    .track_scroll(&horizontal)
                                    .map(|mut el| {
                                        el.style().restrict_scroll_to_axis = Some(true);
                                        el
                                    })
                                    .child(content),
                            )
                    })
                    .collect()
            })
            .track_scroll(scroll)
            .flex_1()
            .min_w(px(0.))
            .h_full()
        };
        let list = div()
            .flex()
            .flex_1()
            .min_h(px(0.))
            .child(pane(false).border_r_1().border_color(theme.border))
            .child(pane(true));
        div()
            .relative()
            .size_full()
            .flex()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .child(headers)
                    .child(list),
            )
            .when_some(
                tab.frame_id.filter(|_| inspector_visible),
                |el, frame_id| {
                    let inspector = self.render_function_inspector(frame_id, session, cx);
                    if self.wide_inspector {
                        el.child(inspector)
                    } else {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .right_0()
                                .bg(theme.background)
                                .child(inspector),
                        )
                    }
                },
            )
            .into_any_element()
    }

    pub(super) fn render_function_inspector(
        &self,
        frame_id: usize,
        session: &Arc<ShellSession>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let hotspots = self.active_view() == Some(ViewId::Hotspots);
        let frame = &session.profile.frames[frame_id];
        let details = self
            .analysis
            .latest()
            .and_then(|analysis| analysis.details(frame_id));
        let panel = div()
            .id("function-inspector")
            .when(hotspots, |el| {
                el.w(gpui::relative(0.36)).min_w(px(260.0)).max_w(px(420.0))
            })
            .when(!hotspots, |el| el.w(px(272.0)))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .overflow_y_scroll()
            .child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("inspector-function-name")
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(frame.friendly_name.clone())
                                    .tooltip(ui::tooltip::text_tooltip(frame.name.clone())),
                            )
                            .when(hotspots, |el| {
                                el.child(
                                    button("close-function-inspector")
                                        .icon(Icon::X)
                                        .size(ButtonSize::IconXs)
                                        .variant(ButtonVariant::Ghost)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.select_frame(None, cx)
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .truncate()
                            .text_size(px(10.0))
                            .text_color(theme.muted_foreground)
                            .child(frame.module.clone().unwrap_or_default()),
                    ),
            );
        let panel = if hotspots {
            panel.children(topdown::hierarchy(session, Some(frame), cx))
        } else {
            panel
        };
        let Some(details) = details else {
            return panel.into_any_element();
        };
        let function = details.function;
        let stats = [
            ("Self samples", function.self_samples.to_string()),
            ("Inclusive samples", function.inclusive_samples.to_string()),
            ("Self %", format!("{:.1}%", function.self_fraction * 100.0)),
            (
                "Total %",
                format!("{:.1}%", function.inclusive_fraction * 100.0),
            ),
            (
                "Cycles",
                function
                    .metrics
                    .cycles
                    .map(format_count)
                    .unwrap_or_else(|| "-".to_owned()),
            ),
            (
                "Instructions",
                function
                    .metrics
                    .instructions
                    .map(format_count)
                    .unwrap_or_else(|| "-".to_owned()),
            ),
            (
                "IPC",
                function
                    .metrics
                    .ipc
                    .map(|ipc| format!("{ipc:.2}"))
                    .unwrap_or_else(|| "-".to_owned()),
            ),
        ];
        panel
            .when(!hotspots, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .px(px(12.0))
                        .py(px(12.0))
                        .gap_y(px(8.0))
                        .border_b_1()
                        .border_color(theme.border)
                        .children(stats.into_iter().map(|(label, value)| {
                            div()
                                .w(gpui::relative(0.5))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(theme.muted_foreground)
                                        .child(label),
                                )
                                .child(div().mt(px(2.0)).text_size(px(12.0)).child(value))
                        })),
                )
            })
            .children(
                [("Callers", details.callers), ("Callees", details.callees)]
                    .into_iter()
                    .map(|(title, relations)| {
                        div()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .h(px(32.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(12.0))
                                    .bg(theme.muted.opacity(0.35))
                                    .text_size(px(12.0))
                                    .child(title)
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(theme.muted_foreground)
                                            .child("Samples"),
                                    ),
                            )
                            .when(relations.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px(px(12.0))
                                        .py(px(12.0))
                                        .text_size(px(12.0))
                                        .text_color(theme.muted_foreground)
                                        .child(format!("No sampled {}.", title.to_lowercase())),
                                )
                            })
                            .children(relations.into_iter().map(|relation| {
                                let frame_id = relation.frame_id;
                                div()
                                    .id((title, frame_id))
                                    .h(px(32.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px(px(12.0))
                                    .border_t_1()
                                    .border_color(theme.border.opacity(0.6))
                                    .cursor_pointer()
                                    .tooltip(ui::tooltip::text_tooltip(
                                        session.profile.frames[frame_id].name.clone(),
                                    ))
                                    .hover(|el| el.bg(theme.muted.opacity(0.4)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .font_family(theme.font_mono.clone())
                                            .text_size(px(11.0))
                                            .child(
                                                session.profile.frames[frame_id]
                                                    .friendly_name
                                                    .clone(),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(12.0))
                                            .child(relation.samples.to_string()),
                                    )
                                    .on_click(cx.listener(
                                        move |this, event: &gpui::ClickEvent, _, cx| {
                                            if hotspots && event.click_count() == 1 {
                                                this.select_frame(Some(frame_id), cx);
                                            } else {
                                                this.open_source_tab(frame_id, cx);
                                            }
                                        },
                                    ))
                            }))
                    }),
            )
            .into_any_element()
    }
}

use super::{App, Context, DlgKind, Id, Path, Region, RegionKind, RichText, ScrollArea};
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ReportFormat {
    #[default]
    Text,
    Markdown,
}

impl ReportFormat {
    pub(super) fn extension(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Markdown => "md",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Text => "Текст (.txt)",
            Self::Markdown => "Markdown (.md)",
        }
    }

    pub(super) fn file_name(self) -> String {
        format!("xmath-error.{}", self.extension())
    }
}

struct ErrorReport {
    title: &'static str,
    explanation: String,
    context: String,
    details: String,
}

impl ErrorReport {
    fn render(&self, format: ReportFormat) -> String {
        let version = env!("CARGO_PKG_VERSION");
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        match format {
            ReportFormat::Text => format!(
                "Отчёт об ошибке xmath\n\nxmath {version} ({os}, {arch})\n\n{}\n{}\n\nКонтекст\n{}\n\nТехнические детали\n{}\n",
                self.title, self.explanation, self.context, self.details,
            ),
            ReportFormat::Markdown => format!(
                "# Отчёт об ошибке xmath\n\nxmath {version} ({os}, {arch})\n\n## {}\n\n{}\n\n## Контекст\n\n{}\n\n## Технические детали\n\n{}\n",
                self.title, self.explanation, markdown_block(&self.context), markdown_block(&self.details),
            ),
        }
    }

    fn save(&self, mut path: PathBuf, selected: ReportFormat) -> io::Result<PathBuf> {
        let format = match path.extension() {
            Some(ext) if ext.eq_ignore_ascii_case("txt") => ReportFormat::Text,
            Some(ext) if ext.eq_ignore_ascii_case("md") => ReportFormat::Markdown,
            _ => {
                if let Some(name) = path.file_name() {
                    let mut name = name.to_os_string();
                    name.push(format!(".{}", selected.extension()));
                    path.set_file_name(name);
                }
                selected
            }
        };
        // The fallback path entry has no system overwrite prompt.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Err(error) = file.write_all(self.render(format).as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }
}

fn markdown_block(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) struct ErrorDialog {
    report: ErrorReport,
    format: ReportFormat,
    export_status: Option<Result<PathBuf, String>>,
}

fn io_explanation(error: &io::Error, saving: bool) -> &'static str {
    match (error.kind(), saving) {
        (io::ErrorKind::NotFound, true) => "Папка для сохранения не найдена. Выберите существующую папку и повторите попытку.",
        (io::ErrorKind::NotFound, false) => "Файл не найден. Проверьте его имя и папку, из которой вы его открываете.",
        (io::ErrorKind::PermissionDenied, true) => "Нет доступа на запись. Выберите папку, в которой можно сохранять файлы.",
        (io::ErrorKind::PermissionDenied, false) => "Нет доступа на чтение. Проверьте разрешения файла или откройте доступную копию.",
        (io::ErrorKind::AlreadyExists, true) => "Файл с таким именем уже существует. Выберите другое имя отчёта.",
        (io::ErrorKind::InvalidData, false) => "Файл не удалось прочитать как текст UTF-8. Откройте исходный лист в программе, в которой он создан, и сохраните его в поддерживаемом формате.",
        (_, true) => "Проверьте путь, свободное место и доступ к папке. Затем попробуйте сохранить файл ещё раз.",
        (_, false) => "Проверьте, что выбранный файл доступен, и попробуйте открыть его снова.",
    }
}

fn evaluation_explanation(error: &str, parse_error: bool) -> String {
    if let Some(name) = error
        .strip_prefix("функция '")
        .and_then(|s| s.strip_suffix("' не определена"))
    {
        return format!("XMath не нашёл функцию «{name}». Проверьте её имя и регистр букв. Если это ваша функция, определите её выше по листу. Для встроенной функции проверьте список «Вставка → Функция».");
    }
    if let Some(name) = error
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix("' не определена"))
    {
        return format!("XMath не знает значение «{name}». Проверьте имя и задайте значение выше по листу или слева в той же строке. Проверьте также ошибки в самом определении.");
    }
    let detail = error.to_lowercase();
    let hint = if detail.contains('■') {
        return "В формуле осталось пустое поле (■). Щёлкните по нему и введите недостающее выражение.".into();
    } else if detail.contains("деление на ноль") {
        return "Знаменатель оказался равен нулю. Проверьте значения переменных в знаменателе или обработайте этот случай отдельно.".into();
    } else if detail.contains("no such file") || detail.contains("os error 2") {
        return "XMath не нашёл файл, указанный в этой области. Проверьте его имя и расположение. Относительные пути отсчитываются от папки сохранённого листа.".into();
    } else if detail.contains("permission denied") {
        return "У XMath нет доступа к файлу или папке, указанным в этой области. Проверьте разрешения или выберите другое расположение.".into();
    } else if detail == "незакрытая строка" {
        return "В формуле не закрыта строка. Поставьте кавычку в конце текста.".into();
    } else if parse_error {
        "Проверьте скобки и операторы рядом с указанным местом в формуле."
    } else if detail.contains("единиц") || detail.contains("размерност") {
        "Проверьте единицы измерения у слагаемых, аргументов функции и сравниваемых величин."
    } else if detail.contains("решение не найдено") || detail.contains("начальное приближение")
    {
        "Проверьте уравнения и ограничения. Задайте подходящее начальное значение неизвестной выше формулы."
    } else {
        ""
    };
    let error = error.trim_end();
    let end = if error.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    if hint.is_empty() {
        format!("{error}{end}")
    } else {
        format!("{error}{end} {hint}")
    }
}

impl App {
    fn show_error(&mut self, report: ErrorReport) {
        self.doc.status = report.title.into();
        self.error_dlg = Some(ErrorDialog {
            report,
            format: ReportFormat::default(),
            export_status: None,
        });
    }

    pub(super) fn show_document_error(
        &mut self,
        title: &'static str,
        explanation: &str,
        detail: String,
    ) {
        self.show_error(ErrorReport {
            title,
            explanation: explanation.into(),
            context: format!("Лист «{}»", self.doc_name()),
            details: detail,
        });
    }

    pub(super) fn show_file_error(
        &mut self,
        title: &'static str,
        path: &Path,
        error: &io::Error,
        saving: bool,
    ) {
        let explanation = if !saving
            && error.kind() == io::ErrorKind::InvalidData
            && path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("xmcdz") || ext.eq_ignore_ascii_case("mcd")
            }) {
            "Откройте этот лист в Mathcad 15 и сохраните его как обычный файл .xmcd. Затем откройте новую копию в XMath."
        } else {
            io_explanation(error, saving)
        };
        self.show_file_problem(title, path, explanation, error.to_string());
    }

    pub(super) fn show_file_problem(
        &mut self,
        title: &'static str,
        path: &Path,
        explanation: &str,
        details: String,
    ) {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        self.show_error(ErrorReport {
            title,
            explanation: explanation.into(),
            context: format!("Файл «{name}»"),
            details,
        });
    }

    pub(super) fn show_region_error(&mut self, region: &Region, details: String) {
        let (title, source, parsing) = match &region.kind {
            RegionKind::Math { source } => (
                "Ошибка в формуле",
                source.clone(),
                xmath_core::parse_statement(source).err(),
            ),
            RegionKind::Plot { x, xs, y, .. } => {
                let x = if xs.is_empty() {
                    x.clone()
                } else {
                    xs.join(", ")
                };
                (
                    "Не удалось построить график",
                    format!("X = {x}\nY = {}", y.join(", ")),
                    None,
                )
            }
            RegionKind::Plot3d { expr, .. } => ("Не удалось построить график", expr.clone(), None),
            RegionKind::Reference { href } => {
                ("Не удалось открыть ссылку на лист", href.clone(), None)
            }
            _ => return,
        };
        let mut context = format!(
            "Лист «{}», область №{}\n{source}",
            self.doc_name(),
            region.id
        );
        if let Some(prefix) = parsing.as_ref().and_then(|error| source.get(..error.pos)) {
            let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
            let column = prefix
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count()
                + 1;
            if source.contains('\n') {
                context.push_str(&format!("\nСтрока {line}, позиция {column}"));
            } else {
                context.push_str(&format!("\nПозиция в формуле {column}"));
            }
        }
        let explanation = evaluation_explanation(&details, parsing.is_some());
        self.show_error(ErrorReport {
            title,
            explanation,
            context,
            details,
        });
    }

    pub(super) fn save_error_report(&mut self, path: PathBuf, format: ReportFormat) {
        if let Some(dialog) = &mut self.error_dlg {
            dialog.export_status = Some(
                dialog
                    .report
                    .save(path, format)
                    .map_err(|error| io_explanation(&error, true).into()),
            );
        }
    }

    pub(super) fn error_window(&mut self, ctx: &Context) {
        if self.file_job.is_some() || self.path_dlg.is_some() {
            return;
        }
        let Some(dialog) = &mut self.error_dlg else {
            return;
        };
        let frame = egui::Frame::window(&ctx.style())
            .fill(super::PANEL)
            .inner_margin(14);
        let response = egui::Modal::new(Id::new("xmath-error-dialog"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() - 48.0).clamp(160.0, 500.0));
                ui.heading(dialog.report.title);
                ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 165.0).max(100.0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(&dialog.report.explanation)
                                .wrap()
                                .selectable(true),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(&dialog.report.context)
                                .wrap()
                                .selectable(true),
                        );
                        ui.collapsing("Технические детали", |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&dialog.report.details).monospace())
                                    .wrap()
                                    .selectable(true),
                            );
                        });
                    });
                ui.separator();
                if let Some(status) = &dialog.export_status {
                    match status {
                        Ok(path) => {
                            ui.label(format!("Отчёт сохранён в «{}».", path.display()));
                        }
                        Err(message) => {
                            ui.colored_label(super::RED, message);
                        }
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("report-format")
                        .selected_text(dialog.format.label())
                        .show_ui(ui, |ui| {
                            for format in [ReportFormat::Text, ReportFormat::Markdown] {
                                ui.selectable_value(&mut dialog.format, format, format.label());
                            }
                        });
                    let save = ui.button("Сохранить отчёт…").clicked();
                    let close = ui.button("Закрыть").clicked();
                    (save.then_some(dialog.format), close)
                })
                .inner
            });
        let (save, close) = response.inner;
        if let Some(format) = save {
            self.start_dialog(ctx, DlgKind::ErrorReport(format), None);
        } else if close || response.should_close() {
            self.error_dlg = None;
        }
    }
}

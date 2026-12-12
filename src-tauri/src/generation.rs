use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
};

use chrono::{Datelike, Local};

use crate::{
    error::AppError,
    excel::load_sheet_rows,
    models::{
        AppSettings, BindingSourceType, ConfigFieldKey, GenerationFailure, GenerationMode,
        GenerationPreview, GenerationResult, GenerationRule, PlaceholderBinding, SystemVariableKey,
    },
    template::render_docx,
};

fn system_token(vocab: &crate::models::FieldVocabulary, key: SystemVariableKey) -> &str {
    vocab
        .system_variables
        .iter()
        .find(|item| item.key == key)
        .map(|item| item.token.as_str())
        .unwrap_or("")
}

/// 仅接受稳定语义 key（serde snake_case），不与用户 token 词面抢匹配。
fn parse_config_field_key(value: &str) -> Option<ConfigFieldKey> {
    match value.trim() {
        "account_name" => Some(ConfigFieldKey::AccountName),
        "account_number" => Some(ConfigFieldKey::AccountNumber),
        "bank_name" => Some(ConfigFieldKey::BankName),
        _ => None,
    }
}

fn parse_system_variable_key(value: &str) -> Option<SystemVariableKey> {
    match value.trim() {
        "letter_number" => Some(SystemVariableKey::LetterNumber),
        "date" => Some(SystemVariableKey::Date),
        "current_year" => Some(SystemVariableKey::CurrentYear),
        "serial" => Some(SystemVariableKey::Serial),
        _ => None,
    }
}

fn sanitize_file_name(value: &str) -> String {
    value.chars()
        .filter(|c| !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect::<String>()
}

// Parse exact minor units. Reject malformed thousands separators and sub-cent values.
fn parse_cents(value: &str) -> Option<i128> {
    let raw = value.trim();
    let unsigned = raw.strip_prefix('-').or_else(|| raw.strip_prefix('+')).unwrap_or(raw);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if fraction.is_empty() || fraction.len() > 2 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    for (i, part) in whole.split(',').enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())
            || (i == 0 && whole.contains(',') && part.len() > 3)
            || (i > 0 && part.len() != 3)
        {
            return None;
        }
    }
    let units = whole.replace(',', "").parse::<i128>().ok()?;
    let cents = fraction.parse::<i128>().ok()? * if fraction.len() == 1 { 10 } else { 1 };
    let total = units.checked_mul(100)?.checked_add(cents)?;
    Some(if raw.starts_with('-') { -total } else { total })
}

fn format_cents(amount: i128) -> String {
    let n = amount.unsigned_abs();
    format!("{}{}.{:02}", if amount < 0 { "-" } else { "" }, n / 100, n % 100)
}

fn resolve_output_dir(rule: &GenerationRule, template_path: &str) -> Result<PathBuf, AppError> {
    if let Some(output_dir) = &rule.output_dir {
        let path = PathBuf::from(output_dir);
        std::fs::create_dir_all(&path)?;
        return Ok(path);
    }
    let base = Path::new(template_path)
        .parent()
        .ok_or_else(|| AppError::Message("无法定位模板所在目录".into()))?;
    let dir = base.join(format!("生成结果_{}", Local::now().format("%Y%m%d_%H%M%S")));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn apply_template_string(template: &str, values: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (key, value) in values {
        result = result.replace(&format!("{{{{{key}}}}}"), value);
        result = result.replace(&format!("%{key}%"), value);
    }
    sanitize_file_name(&result)
}

fn build_grouped_rows(
    rows: &[HashMap<String, String>],
    rule: &GenerationRule,
) -> Result<Vec<HashMap<String, String>>, AppError> {
    if matches!(rule.mode, GenerationMode::Row) {
        return Ok(rows.to_vec());
    }
    if rule.group_by_fields.is_empty() {
        return Err(AppError::Message("分组生成必须指定分组字段".into()));
    }
    let mut fields = HashSet::new();
    for field in rule.group_by_fields.iter().chain(&rule.sum_fields) {
        if field.trim().is_empty() || !fields.insert(field) {
            return Err(AppError::Message(format!("分组及汇总字段不能留空或重复：{field}")));
        }
    }

    // Preserve first-seen order so preview and generation assign the same serials.
    let mut indices = HashMap::new();
    let mut groups: Vec<(HashMap<String, String>, Vec<i128>)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let line = index + 1;
        let mut key = Vec::new();
        for field in &rule.group_by_fields {
            let value = row.get(field).filter(|v| !v.trim().is_empty()).ok_or_else(||
                AppError::Message(format!("第 {line} 条数据的分组字段「{field}」缺失或为空"))
            )?;
            key.push(value.as_str());
        }
        let position = *indices.entry(key).or_insert_with(|| {
            groups.push((row.clone(), vec![0; rule.sum_fields.len()]));
            groups.len() - 1
        });
        for (field, total) in rule.sum_fields.iter().zip(&mut groups[position].1) {
            let cents = row.get(field).and_then(|s| parse_cents(s)).ok_or_else(||
                AppError::Message(format!("第 {line} 条数据的「{field}」金额缺失或格式无效，请填写最多两位小数的数字"))
            )?;
            *total = total.checked_add(cents).ok_or_else(||
                AppError::Message(format!("第 {line} 条数据的「{field}」合计超出范围"))
            )?;
        }
    }
    Ok(groups.into_iter().map(|(mut row, totals)| {
        for (field, amount) in rule.sum_fields.iter().zip(totals) {
            row.insert(field.clone(), format_cents(amount));
        }
        row
    }).collect())
}

fn missing_bindings(bindings: &[PlaceholderBinding]) -> Vec<String> {
    bindings
        .iter()
        .filter(|binding| binding.source_value.trim().is_empty())
        .map(|binding| binding.placeholder.clone())
        .collect()
}

fn config_value(
    settings: &AppSettings,
    row: &HashMap<String, String>,
    field: &str,
) -> String {
    let lookup_column = settings.field_vocabulary.bank_lookup_column.trim();
    if lookup_column.is_empty() {
        return String::new();
    }
    let lookup = row.get(lookup_column).cloned().unwrap_or_default();
    let found = settings
        .bank_mappings
        .iter()
        .find(|mapping| mapping.key == lookup);
    let field_key = match parse_config_field_key(field) {
        Some(key) => key,
        None => return String::new(),
    };
    match (found, field_key) {
        (Some(mapping), ConfigFieldKey::AccountName) => mapping.account_name.clone(),
        (Some(mapping), ConfigFieldKey::AccountNumber) => mapping.account_number.clone(),
        (Some(mapping), ConfigFieldKey::BankName) => mapping.bank_name.clone(),
        _ => String::new(),
    }
}

fn system_value(
    source_value: &str,
    letter_number: &str,
    date_value: &str,
    serial_number: usize,
) -> String {
    match parse_system_variable_key(source_value) {
        Some(SystemVariableKey::LetterNumber) => letter_number.to_string(),
        Some(SystemVariableKey::Date) => format_date(date_value),
        Some(SystemVariableKey::CurrentYear) => Local::now().year().to_string(),
        Some(SystemVariableKey::Serial) => serial_number.to_string(),
        None => String::new(),
    }
}

fn expand_letter_number(
    template: &str,
    settings: &AppSettings,
    date_value: &str,
    serial_number: usize,
) -> String {
    let mut result = template.to_string();
    let year = Local::now().year().to_string();
    let serial = serial_number.to_string();
    let formatted_date = format_date(date_value);
    for (key, value) in [
        (SystemVariableKey::CurrentYear, year.as_str()),
        (SystemVariableKey::Serial, serial.as_str()),
        (SystemVariableKey::Date, formatted_date.as_str()),
    ] {
        let token = system_token(&settings.field_vocabulary, key);
        if token.is_empty() {
            continue;
        }
        result = result.replace(&format!("{{{{{token}}}}}"), value);
        result = result.replace(&format!("%{token}%"), value);
    }
    result
}

pub fn validate_generation_inputs(
    settings: &AppSettings,
    bindings: &[PlaceholderBinding],
    rule: &GenerationRule,
) -> Result<(), AppError> {
    if rule.letter_number_template.trim().is_empty() {
        return Err(AppError::Message(
            "函号模板未配置，请在设置中填写后重试".into(),
        ));
    }
    if rule.file_name_template.trim().is_empty() {
        return Err(AppError::Message(
            "文件名模板未配置，请在设置中填写后重试".into(),
        ));
    }
    for binding in bindings {
        // 空 source_value 由 missing_bindings 路径报「尚未完成绑定」
        if binding.source_value.trim().is_empty() {
            continue;
        }
        match binding.source_type {
            BindingSourceType::System => {
                let key = parse_system_variable_key(&binding.source_value).ok_or_else(|| {
                    AppError::Message(format!(
                        "系统变量绑定「{}」使用了未知标识",
                        binding.placeholder
                    ))
                })?;
                let token = system_token(&settings.field_vocabulary, key);
                if token.trim().is_empty() {
                    return Err(AppError::Message(format!(
                        "系统变量 token 未配置，无法解析「{}」",
                        binding.placeholder
                    )));
                }
            }
            BindingSourceType::Config => {
                let key = parse_config_field_key(&binding.source_value).ok_or_else(|| {
                    AppError::Message(format!(
                        "配置映射绑定「{}」使用了未知标识",
                        binding.placeholder
                    ))
                })?;
                let token = settings
                    .field_vocabulary
                    .config_fields
                    .iter()
                    .find(|item| item.key == key)
                    .map(|item| item.token.as_str())
                    .unwrap_or("");
                if token.trim().is_empty() {
                    return Err(AppError::Message(format!(
                        "配置映射 token 未配置，无法解析「{}」",
                        binding.placeholder
                    )));
                }
                if settings.field_vocabulary.bank_lookup_column.trim().is_empty() {
                    return Err(AppError::Message(
                        "银行查找列未配置，请在设置的字段词表中填写".into(),
                    ));
                }
                if settings.bank_mappings.is_empty() {
                    return Err(AppError::Message(
                        "配置映射为空，请先在设置中维护银行映射".into(),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn format_date(date_str: &str) -> String {
    // 将 "YYYY-MM-DD" 格式转换为 "YYYY年MM月DD日" 格式
    if date_str.len() == 10 && date_str.chars().nth(4) == Some('-') && date_str.chars().nth(7) == Some('-') {
        let parts: Vec<&str> = date_str.split('-').collect();
        if parts.len() == 3 {
            return format!("{}年{}月{}日", parts[0], parts[1], parts[2]);
        }
    }
    date_str.to_string()
}

fn resolve_replacements(
    row: &HashMap<String, String>,
    bindings: &[PlaceholderBinding],
    settings: &AppSettings,
    letter_number: &str,
    date_value: &str,
    serial_number: usize,
) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for def in &settings.field_vocabulary.system_variables {
        if def.token.trim().is_empty() {
            continue;
        }
        let computed = match def.key {
            SystemVariableKey::LetterNumber => letter_number.to_string(),
            SystemVariableKey::Date => format_date(date_value),
            SystemVariableKey::CurrentYear => Local::now().year().to_string(),
            SystemVariableKey::Serial => serial_number.to_string(),
        };
        values.insert(def.token.clone(), computed);
    }
    for binding in bindings {
        let resolved = match binding.source_type {
            BindingSourceType::Excel => row.get(&binding.source_value).cloned().unwrap_or_default(),
            BindingSourceType::System => system_value(
                &binding.source_value,
                letter_number,
                date_value,
                serial_number,
            ),
            BindingSourceType::Fixed => binding.source_value.clone(),
            BindingSourceType::Config => config_value(settings, row, &binding.source_value),
        };
        values.insert(binding.placeholder.clone(), resolved);
    }
    values
}

fn libreoffice_binary(_base_resource_dir: &Path) -> Option<PathBuf> {
    let binary_name = if cfg!(target_os = "windows") {
        "soffice.exe"
    } else {
        "soffice"
    };
    
    // Windows: 尝试在系统PATH中查找
    if cfg!(target_os = "windows") {
        if let Ok(output) = std::process::Command::new("where")
            .arg(binary_name)
            .output() {
            if output.status.success() {
                if let Ok(path_str) = std::str::from_utf8(&output.stdout) {
                    let first_line = path_str.lines().next().unwrap_or("").trim();
                    if !first_line.is_empty() {
                        let system_path = PathBuf::from(first_line);
                        if system_path.exists() {
                            println!("Found LibreOffice in system PATH: {}", system_path.display());
                            return Some(system_path);
                        }
                    }
                }
            }
        }
    } else {
        // macOS/Linux: 使用 which 命令
        if let Ok(output) = std::process::Command::new("which")
            .arg(binary_name)
            .output() {
            if output.status.success() {
                if let Ok(path_str) = std::str::from_utf8(&output.stdout) {
                    let system_path = PathBuf::from(path_str.trim());
                    if system_path.exists() {
                        println!("Found LibreOffice in system PATH: {}", system_path.display());
                        return Some(system_path);
                    }
                }
            }
        }
    }
    
    // macOS: 尝试默认安装路径
    if cfg!(target_os = "macos") {
        let macos_candidates = vec![
            PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice"),
            PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice.bin"),
        ];
        for path in &macos_candidates {
            if path.exists() {
                println!("Found LibreOffice at: {}", path.display());
                return Some(path.clone());
            }
        }
    }
    
    println!("LibreOffice not found in system PATH");
    None
}

pub fn preview_generation(
    _template_path: &str,
    file_path: &str,
    bindings: &[PlaceholderBinding],
    rule: &GenerationRule,
    manual_rows: Option<Vec<HashMap<String, String>>>,
    settings: &AppSettings,
) -> Result<GenerationPreview, AppError> {
    validate_generation_inputs(settings, bindings, rule)?;
    let rows = match manual_rows {
        Some(rows) if !rows.is_empty() => rows,
        _ => load_sheet_rows(file_path, &rule.sheet_name)?,
    };
    let grouped = build_grouped_rows(&rows, rule)?;
    let missing = missing_bindings(bindings);
    let serial_number = rule.start_number as usize;
    let letter_number = expand_letter_number(&rule.letter_number_template, settings, &rule.date_value, serial_number);
    let replacements = resolve_replacements(
        grouped.first().ok_or_else(|| AppError::Message("没有可预览的数据".into()))?,
        bindings,
        settings,
        &letter_number,
        &rule.date_value,
        serial_number,
    );

    Ok(GenerationPreview {
        total_input_rows: rows.len(),
        total_letters: grouped.len(),
        sample_file_name: apply_template_string(&rule.file_name_template, &replacements),
        missing_bindings: missing,
    })
}

pub fn generate_letters(
    resource_dir: &Path,
    settings: &AppSettings,
    template_path: &str,
    file_path: &str,
    bindings: &[PlaceholderBinding],
    rule: &GenerationRule,
    manual_rows: Option<Vec<HashMap<String, String>>>,
) -> Result<GenerationResult, AppError> {
    validate_generation_inputs(settings, bindings, rule)?;
    let missing = missing_bindings(bindings);
    if !missing.is_empty() {
        return Err(AppError::Message(format!(
            "以下关键词尚未完成绑定: {}",
            missing.join("、")
        )));
    }

    let rows = match manual_rows {
        Some(rows) if !rows.is_empty() => rows,
        _ => load_sheet_rows(file_path, &rule.sheet_name)?,
    };
    let grouped = build_grouped_rows(&rows, rule)?;
    let output_dir = resolve_output_dir(rule, template_path)?;
    let mut failures = Vec::new();
    let mut docx_success_count = 0;
    let mut pdf_success_count = 0;
    let mut pdf_converter_available = rule.export_pdf;

    // 检查是否有可用的 PDF 转换工具
    if rule.export_pdf {
        if let Ok(output) = Command::new("unoconv").arg("--version").output() {
            if !output.status.success() {
                pdf_converter_available = false;
            }
        } else if let None = libreoffice_binary(resource_dir) {
            pdf_converter_available = false;
        }
    }

    let mut seen = HashSet::new();
    let mut jobs = Vec::with_capacity(grouped.len());
    for (index, row) in grouped.iter().enumerate() {
        let serial_number = rule.start_number as usize + index;
        let letter_number = expand_letter_number(&rule.letter_number_template, settings, &rule.date_value, serial_number);
        let replacements =
            resolve_replacements(row, bindings, settings, &letter_number, &rule.date_value, serial_number);
        let file_name = apply_template_string(&rule.file_name_template, &replacements);
        let target = plan_target(&output_dir, &file_name, rule.export_pdf, &mut seen)?;
        jobs.push((target, replacements));
    }

    for (target_docx, replacements) in jobs {
        match render_docx(template_path, &target_docx, &replacements) {
            Ok(()) => {
                docx_success_count += 1;
                if rule.export_pdf && pdf_converter_available {
                    match convert_to_pdf(resource_dir, &target_docx, &output_dir) {
                        Ok(()) => pdf_success_count += 1,
                        Err(error) => failures.push(GenerationFailure {
                            target: target_docx.to_string_lossy().into_owned(),
                            reason: error.to_string(),
                        }),
                    }
                }
            }
            Err(error) => failures.push(GenerationFailure {
                target: target_docx.to_string_lossy().into_owned(),
                reason: error.to_string(),
            }),
        }
    }

    // 如果没有可用的 PDF 转换工具但用户要求导出 PDF，添加提示信息
    if rule.export_pdf && !pdf_converter_available && docx_success_count > 0 {
        println!("警告：未找到 PDF 转换工具，只生成了 DOCX 文件。请安装 LibreOffice 或 unoconv 以启用 PDF 导出功能。");
    }

    Ok(GenerationResult {
        total_input_rows: rows.len(),
        total_letters: grouped.len(),
        docx_success_count,
        pdf_success_count,
        failures,
        output_dir: output_dir.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        ConfigFieldDef, FieldVocabulary, ProfileDefaults, SystemVariableDef,
    };

    #[test]
    fn amounts_are_exact_and_invalid_input_is_rejected() {
        assert_eq!(parse_cents(" -1,234.5 "), Some(-123450));
        assert_eq!(format_cents(-1), "-0.01");
        for invalid in ["", "￥1000", "1,00", "1.234", "NaN", "1e6", "0.", "1. 2"] {
            assert_eq!(parse_cents(invalid), None);
        }
        assert_eq!(parse_cents(&i128::MAX.to_string()), None);
    }

    #[test]
    fn grouped_rows_validate_every_row_and_preserve_order() {
        let mut rule = GenerationRule {
            mode: GenerationMode::Grouped,
            sheet_name: String::new(),
            group_by_fields: vec!["payer".into(), "bank".into()],
            sum_fields: vec!["amount".into()],
            start_number: 1,
            letter_number_template: "X".into(),
            file_name_template: "X".into(),
            date_value: String::new(),
            export_pdf: false,
            output_dir: None,
        };
        let row = |payer: &str, bank: &str, amount: &str| HashMap::from([
            (String::from("payer"), payer.to_owned()),
            (String::from("bank"), bank.to_owned()),
            (String::from("amount"), amount.to_owned()),
        ]);
        let rows = [row("A||B", "C", "0.10"), row("A", "B||C", "9"), row("A||B", "C", "0.20")];
        let result = build_grouped_rows(&rows, &rule).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["amount"], "0.30");
        assert_eq!(result[1]["amount"], "9.00");
        assert!(build_grouped_rows(&[row("A", "B", "invalid")], &rule).is_err());
        assert!(build_grouped_rows(&[row("A", " ", "1")], &rule).is_err());
        rule.group_by_fields = vec!["unknown".into()];
        assert!(build_grouped_rows(&rows, &rule).is_err());
        rule.group_by_fields.clear();
        assert!(build_grouped_rows(&rows, &rule).is_err());
        rule.mode = GenerationMode::Row;
        assert_eq!(build_grouped_rows(&rows, &rule).unwrap(), rows.to_vec());
    }

    #[test]
    fn output_rejects_duplicate_names_and_never_truncates_existing_files() {
        let dir = std::env::temp_dir().join(format!("payment-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut seen = HashSet::new();
        let target = plan_target(&dir, "A", true, &mut seen).unwrap();
        assert!(plan_target(&dir, "a.DOCX", true, &mut seen).is_err());
        std::fs::write(target.with_extension("pdf"), b"pdf").unwrap();
        assert!(plan_target(&dir, "A", true, &mut HashSet::new()).is_err());
        std::fs::write(&target, b"old").unwrap();
        assert!(plan_target(&dir, "A", false, &mut HashSet::new()).is_err());
        assert!(crate::template::write_new(&target, &mut &b"new"[..]).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old".to_vec());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn sample_settings() -> AppSettings {
        AppSettings {
            help_widget_pinned: true,
            help_widget_collapsed: false,
            recent_template_paths: vec![],
            recent_data_source_paths: vec![],
            onboarding_completed: true,
            profile: ProfileDefaults {
                letter_number_template: "TEST〔{{Y}}{{S}}〕".into(),
                file_name_template: "{{L}}.docx".into(),
                start_number: 1,
                export_pdf: false,
            },
            field_vocabulary: FieldVocabulary {
                system_variables: vec![
                    SystemVariableDef { key: SystemVariableKey::LetterNumber, token: "L".into() },
                    SystemVariableDef { key: SystemVariableKey::Date, token: "D".into() },
                    SystemVariableDef { key: SystemVariableKey::CurrentYear, token: "Y".into() },
                    SystemVariableDef { key: SystemVariableKey::Serial, token: "S".into() },
                ],
                config_fields: vec![
                    ConfigFieldDef { key: ConfigFieldKey::AccountName, token: "NM".into() },
                    ConfigFieldDef { key: ConfigFieldKey::AccountNumber, token: "AC".into() },
                    ConfigFieldDef { key: ConfigFieldKey::BankName, token: "BK".into() },
                ],
                bank_lookup_column: "Org".into(),
                default_group_by_fields: vec![],
                default_sum_fields: vec![],
                default_manual_columns: vec![],
            },
            bank_mappings: vec![crate::models::BankMapping {
                key: "OrgA".into(),
                account_name: "Acct Name".into(),
                account_number: "999".into(),
                bank_name: "Some Bank".into(),
            }],
        }
    }

    #[test]
    fn expand_letter_number_uses_configured_tokens() {
        let settings = sample_settings();
        let expanded = expand_letter_number("TEST〔{{Y}}{{S}}〕", &settings, "2026-05-15", 7);
        assert!(expanded.starts_with("TEST〔"));
        assert!(expanded.contains('7'));
        let with_date = expand_letter_number("D{{D}}", &settings, "2026-05-15", 1);
        assert_eq!(with_date, "D2026年05月15日");
    }

    #[test]
    fn resolve_replacements_uses_vocabulary_and_config_slots() {
        let settings = sample_settings();
        let mut row = HashMap::new();
        row.insert("Org".to_string(), "OrgA".to_string());
        let bindings = vec![
            PlaceholderBinding {
                placeholder: "who".into(),
                source_type: BindingSourceType::Config,
                source_value: "account_name".into(),
            },
            PlaceholderBinding {
                placeholder: "num".into(),
                source_type: BindingSourceType::System,
                source_value: "serial".into(),
            },
        ];
        let values = resolve_replacements(
            &row,
            &bindings,
            &settings,
            "LETTER-1",
            "2026-05-15",
            3,
        );
        assert_eq!(values.get("who").map(String::as_str), Some("Acct Name"));
        assert_eq!(values.get("num").map(String::as_str), Some("3"));
        assert_eq!(values.get("S").map(String::as_str), Some("3"));
    }

    #[test]
    fn validate_rejects_empty_templates_and_unconfigured_config_binding() {
        let settings = sample_settings();
        let empty_rule = GenerationRule {
            mode: GenerationMode::Row,
            sheet_name: String::new(),
            group_by_fields: vec![],
            sum_fields: vec![],
            start_number: 1,
            letter_number_template: String::new(),
            file_name_template: String::new(),
            date_value: "2026-05-15".into(),
            export_pdf: false,
            output_dir: None,
        };
        assert!(validate_generation_inputs(&settings, &[], &empty_rule).is_err());

        let mut rule = empty_rule.clone();
        rule.letter_number_template = "X{{S}}".into();
        rule.file_name_template = "f.docx".into();
        let config_binding = vec![PlaceholderBinding {
            placeholder: "acc".into(),
            source_type: BindingSourceType::Config,
            source_value: "account_name".into(),
        }];
        let mut no_maps = sample_settings();
        no_maps.bank_mappings.clear();
        assert!(validate_generation_inputs(&no_maps, &config_binding, &rule).is_err());
        assert!(validate_generation_inputs(&settings, &config_binding, &rule).is_ok());
    }

    #[test]
    fn empty_source_value_falls_through_to_missing_bindings() {
        let settings = sample_settings();
        let rule = GenerationRule {
            mode: GenerationMode::Row,
            sheet_name: String::new(),
            group_by_fields: vec![],
            sum_fields: vec![],
            start_number: 1,
            letter_number_template: "X{{S}}".into(),
            file_name_template: "f.docx".into(),
            date_value: "2026-05-15".into(),
            export_pdf: false,
            output_dir: None,
        };
        let bindings = vec![PlaceholderBinding {
            placeholder: "who".into(),
            source_type: BindingSourceType::System,
            source_value: String::new(),
        }];
        assert!(validate_generation_inputs(&settings, &bindings, &rule).is_ok());
        assert_eq!(missing_bindings(&bindings), vec!["who".to_string()]);
    }

    #[test]
    fn parse_keys_reject_chinese_literals() {
        assert!(parse_system_variable_key("函号").is_none());
        assert!(parse_system_variable_key("日期").is_none());
        assert!(parse_config_field_key("户名").is_none());
        assert!(parse_config_field_key("account_name").is_some());
    }
}

fn plan_target(dir: &Path, name: &str, pdf: bool, seen: &mut HashSet<String>) -> Result<PathBuf, AppError> {
    let name = name.trim();
    let stem = if name.to_ascii_lowercase().ends_with(".docx") {
        &name[..name.len() - 5]
    } else {
        name
    };
    if stem.trim_matches([' ', '.']).is_empty() {
        return Err(AppError::Message("生成文件名为空，请检查模板和源数据".into()));
    }
    let target = dir.join(format!("{stem}.docx"));
    if !seen.insert(stem.to_lowercase()) {
        return Err(AppError::Message(format!("批次内文件名重复：{}，请在文件名中加入序号", target.display())));
    }
    if target.try_exists()? || (pdf && target.with_extension("pdf").try_exists()?) {
        return Err(AppError::Message(format!("已存在同名 DOCX 或 PDF，请更改文件名或输出目录：{stem}")));
    }
    Ok(target)
}

// External converters may overwrite their output. Give them an empty, private directory.
fn convert_to_pdf(resource_dir: &Path, target_docx: &Path, output_dir: &Path) -> Result<(), AppError> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let stage = output_dir.join(format!(".pdf-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir(&stage)?;
    let result = (|| -> Result<(), AppError> {
        convert_in_dir(resource_dir, target_docx, &stage)?;
        let pdf = target_docx.with_extension("pdf");
        let source = stage.join(pdf.file_name().ok_or_else(|| AppError::Message("PDF 文件名无效".into()))?);
        let mut file = std::fs::File::open(source)?;
        if file.metadata()?.len() == 0 {
            return Err(AppError::Message("PDF 转换结果为空".into()));
        }
        crate::template::write_new(&pdf, &mut file)
    })();
    let _ = std::fs::remove_dir_all(stage);
    result
}

fn convert_in_dir(resource_dir: &Path, target_docx: &Path, output_dir: &Path) -> Result<(), AppError> {
    // 尝试使用 unoconv
    if let Ok(output) = Command::new("unoconv")
        .arg("-f")
        .arg("pdf")
        .arg("-o")
        .arg(output_dir)
        .arg(target_docx)
        .output() {
        if output.status.success() {
            println!("Successfully converted using unoconv");
            return Ok(());
        }
    }
    
    // 尝试使用 LibreOffice
    match libreoffice_binary(resource_dir) {
        Some(soffice) => {
            let output = Command::new(&soffice)
                .arg("--headless")
                .arg("--convert-to")
                .arg("pdf")
                .arg("--outdir")
                .arg(output_dir)
                .arg(target_docx)
                .output()?;
            if !output.status.success() {
                return Err(AppError::Message(String::from_utf8_lossy(&output.stderr).into_owned()));
            }
            Ok(())
        },
        None => {
            Err(AppError::Message(
                "未找到 PDF 转换工具。请安装 LibreOffice 或 unoconv。".into()
            ))
        }
    }
}

use chrono::Datelike;
use std::collections::HashMap;
use crate::api::TaskLocal;

/// Parses a task title using word-boundary NLP rules to extract natural language due dates
/// such as `"today"`, `"tomorrow"`, `"next week"`, `"next monday"`, or weekday names.
pub fn parse_nlp_task(input: &str) -> (String, Option<chrono::DateTime<chrono::Utc>>) {
    let today = chrono::Local::now().date_naive();
    let tokens: Vec<(usize, usize, &str)> = token_spans(input);
    let mut due_date: Option<chrono::NaiveDate> = None;
    let mut skip_range: Option<std::ops::Range<usize>> = None;

    for i in 0..tokens.len() {
        let w1 = tokens[i].2;
        let w2 = tokens.get(i + 1).map(|t| t.2);

        if w1.eq_ignore_ascii_case("next") {
            if let Some(second) = w2 {
                if second.eq_ignore_ascii_case("week") {
                    due_date = Some(today + chrono::Duration::days(7));
                    skip_range = Some(i..i + 2);
                    break;
                }
                if let Some(wd) = parse_weekday(second) {
                    due_date = Some(next_weekday(today, wd));
                    skip_range = Some(i..i + 2);
                    break;
                }
            }
        }
    }

    if due_date.is_none() {
        for (i, &(_, _, word)) in tokens.iter().enumerate() {
            if word.eq_ignore_ascii_case("tomorrow") {
                due_date = Some(today + chrono::Duration::days(1));
                skip_range = Some(i..i + 1);
                break;
            } else if word.eq_ignore_ascii_case("today") {
                due_date = Some(today);
                skip_range = Some(i..i + 1);
                break;
            }
        }
    }

    if due_date.is_none() {
        for (i, &(_, _, word)) in tokens.iter().enumerate() {
            if let Some(wd) = parse_weekday(word) {
                due_date = Some(next_weekday(today, wd));
                skip_range = Some(i..i + 1);
                break;
            }
        }
    }

    let final_title = match skip_range {
        Some(range) => {
            let kept: Vec<&str> = tokens
                .iter()
                .enumerate()
                .filter(|(idx, _)| !range.contains(idx))
                .map(|(_, &(_, _, word))| word)
                .collect();
            if kept.is_empty() {
                input.trim().to_string()
            } else {
                kept.join(" ")
            }
        }
        None => input.trim().to_string(),
    };

    let due_dt = due_date.map(|d| {
        let naive_dt = d.and_hms_opt(0, 0, 0).expect("Midnight is always valid");
        chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(naive_dt, chrono::Utc)
    });

    (final_title, due_dt)
}

fn token_spans(input: &str) -> Vec<(usize, usize, &str)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;

    for (idx, ch) in input.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                spans.push((s, idx, &input[s..idx]));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        spans.push((s, input.len(), &input[s..]));
    }
    spans
}

fn parse_weekday(word: &str) -> Option<chrono::Weekday> {
    if word.eq_ignore_ascii_case("monday") {
        Some(chrono::Weekday::Mon)
    } else if word.eq_ignore_ascii_case("tuesday") {
        Some(chrono::Weekday::Tue)
    } else if word.eq_ignore_ascii_case("wednesday") {
        Some(chrono::Weekday::Wed)
    } else if word.eq_ignore_ascii_case("thursday") {
        Some(chrono::Weekday::Thu)
    } else if word.eq_ignore_ascii_case("friday") {
        Some(chrono::Weekday::Fri)
    } else if word.eq_ignore_ascii_case("saturday") {
        Some(chrono::Weekday::Sat)
    } else if word.eq_ignore_ascii_case("sunday") {
        Some(chrono::Weekday::Sun)
    } else {
        None
    }
}

fn next_weekday(from: chrono::NaiveDate, target: chrono::Weekday) -> chrono::NaiveDate {
    let mut d = from + chrono::Duration::days(1);
    while d.weekday() != target {
        d += chrono::Duration::days(1);
    }
    d
}

/// Orders tasks hierarchically so subtasks immediately follow their parent task deterministically.
pub fn order_tasks_hierarchically(tasks: Vec<TaskLocal>) -> Vec<TaskLocal> {
    let mut parent_map: HashMap<Option<String>, Vec<TaskLocal>> = HashMap::new();

    for task in tasks {
        parent_map.entry(task.parent.clone()).or_default().push(task);
    }

    let mut ordered = Vec::new();
    let root_tasks = parent_map.remove(&None).unwrap_or_default();

    fn add_with_children(
        task: TaskLocal,
        parent_map: &mut HashMap<Option<String>, Vec<TaskLocal>>,
        ordered: &mut Vec<TaskLocal>,
    ) {
        let id = task.id.clone();
        ordered.push(task);
        if let Some(children) = parent_map.remove(&Some(id)) {
            for child in children {
                add_with_children(child, parent_map, ordered);
            }
        }
    }

    for root in root_tasks {
        add_with_children(root, &mut parent_map, &mut ordered);
    }

    let mut orphan_keys: Vec<Option<String>> = parent_map.keys().cloned().collect();
    orphan_keys.sort();
    for key in orphan_keys {
        if let Some(orphans) = parent_map.remove(&key) {
            for orphan in orphans {
                add_with_children(orphan, &mut parent_map, &mut ordered);
            }
        }
    }

    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_task(id: &str, parent: Option<&str>) -> TaskLocal {
        TaskLocal {
            id: id.to_string(),
            list_id: "l1".to_string(),
            title: Some(id.to_string()),
            is_completed: false,
            notes: None,
            due: None,
            completed: None,
            parent: parent.map(str::to_string),
            updated: None,
            is_dirty: false,
            is_deleted: false,
        }
    }

    #[test]
    fn test_parse_nlp_task_today_tomorrow() {
        let today = chrono::Local::now().date_naive();

        let (title1, due1) = parse_nlp_task("Buy milk today");
        assert_eq!(title1, "Buy milk");
        assert_eq!(due1.map(|d| d.date_naive()), Some(today));

        let (title2, due2) = parse_nlp_task("Finish report tomorrow");
        assert_eq!(title2, "Finish report");
        assert_eq!(
            due2.map(|d| d.date_naive()),
            Some(today + chrono::Duration::days(1))
        );
    }

    #[test]
    fn test_parse_nlp_task_weekday() {
        let (title, due) = parse_nlp_task("Team sync next monday");
        assert_eq!(title, "Team sync");
        assert_eq!(due.map(|d| d.weekday()), Some(chrono::Weekday::Mon));
    }

    #[test]
    fn test_parse_nlp_task_no_date() {
        let (title, due) = parse_nlp_task("Read documentation");
        assert_eq!(title, "Read documentation");
        assert!(due.is_none());
    }

    #[test]
    fn test_parse_nlp_task_unicode_safe() {
        let (title1, due1) = parse_nlp_task("İzmir trip today");
        assert_eq!(title1, "İzmir trip");
        assert!(due1.is_some());

        let (title2, due2) = parse_nlp_task("Straße tomorrow");
        assert_eq!(title2, "Straße");
        assert!(due2.is_some());
    }

    #[test]
    fn test_parse_nlp_task_word_boundaries() {
        let (title1, due1) = parse_nlp_task("Today's notes");
        assert_eq!(title1, "Today's notes");
        assert!(due1.is_none());

        let (title2, due2) = parse_nlp_task("Visit tomorrowland");
        assert_eq!(title2, "Visit tomorrowland");
        assert!(due2.is_none());
    }

    #[test]
    fn test_order_tasks_hierarchically_deterministic() {
        let tasks = vec![
            make_task("c1", Some("p1")),
            make_task("p1", None),
            make_task("orphan_b", Some("missing_b")),
            make_task("orphan_a", Some("missing_a")),
            make_task("p2", None),
        ];
        let ordered: Vec<String> = order_tasks_hierarchically(tasks)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ordered, vec!["p1", "c1", "p2", "orphan_a", "orphan_b"]);
    }
}

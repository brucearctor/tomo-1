use std::collections::BTreeSet;

/// Policy governing prior-study prefetch selection before longitudinal inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchPolicy {
    pub max_priors: usize,
    pub lookback_days: u32,
    pub match_modality: bool,
    pub match_body_part: bool,
}

impl Default for PrefetchPolicy {
    fn default() -> Self {
        Self {
            max_priors: 3,
            lookback_days: 365,
            match_modality: true,
            match_body_part: true,
        }
    }
}

/// Candidate prior study metadata returned by a Query/Retrieve index (e.g. C-FIND).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyCandidate {
    pub study_instance_uid: String,
    pub patient_id: String,
    pub study_date: String,
    pub modality: String,
    pub body_part: String,
}

/// Result of applying a [`PrefetchPolicy`] to candidate prior studies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchPlan {
    pub current_study_uid: String,
    pub selected_prior_uids: Vec<String>,
}

/// Selects prior studies for a patient deterministically, newest-first, enforcing
/// lookback window, optional modality/body-part matching, UID deduplication, and `max_priors`.
pub fn select_prior_studies(
    current: &StudyCandidate,
    candidates: &[StudyCandidate],
    policy: &PrefetchPolicy,
) -> PrefetchPlan {
    if policy.max_priors == 0 {
        return PrefetchPlan {
            current_study_uid: current.study_instance_uid.clone(),
            selected_prior_uids: Vec::new(),
        };
    }

    let current_days = parse_yyyymmdd_days(&current.study_date);
    let cutoff_days = current_days.map(|d| d.saturating_sub(policy.lookback_days as i64));

    let mut seen_uids = BTreeSet::new();
    let mut eligible: Vec<(&str, &str)> = Vec::new();

    for cand in candidates {
        if cand.study_instance_uid.is_empty()
            || cand.study_instance_uid == current.study_instance_uid
        {
            continue;
        }
        if !current.patient_id.is_empty() && cand.patient_id != current.patient_id {
            continue;
        }
        if policy.match_modality
            && !current.modality.is_empty()
            && !cand.modality.eq_ignore_ascii_case(&current.modality)
        {
            continue;
        }
        if policy.match_body_part
            && !current.body_part.is_empty()
            && !cand.body_part.eq_ignore_ascii_case(&current.body_part)
        {
            continue;
        }
        if let (Some(curr_d), Some(cutoff_d)) = (current_days, cutoff_days) {
            match parse_yyyymmdd_days(&cand.study_date) {
                Some(cand_d) if cand_d <= curr_d && cand_d >= cutoff_d => {}
                _ => continue,
            }
        }
        if seen_uids.insert(cand.study_instance_uid.as_str()) {
            eligible.push((cand.study_date.as_str(), cand.study_instance_uid.as_str()));
        }
    }

    // Sort newest study date first; break ties deterministically by StudyInstanceUID.
    eligible.sort_by(|a, b| b.0.cmp(a.0).then_with(|| a.1.cmp(b.1)));
    eligible.truncate(policy.max_priors);

    PrefetchPlan {
        current_study_uid: current.study_instance_uid.clone(),
        selected_prior_uids: eligible
            .into_iter()
            .map(|(_, uid)| uid.to_string())
            .collect(),
    }
}

/// Builds standard DICOM Study-Root C-FIND identifier keys `(tag_name, value)`
/// to query candidate priors from a remote peer SCP.
pub fn build_prior_find_keys(
    current: &StudyCandidate,
    policy: &PrefetchPolicy,
) -> Vec<(String, String)> {
    let mut keys = vec![
        ("QueryRetrieveLevel".to_string(), "STUDY".to_string()),
        ("PatientID".to_string(), current.patient_id.clone()),
        ("StudyInstanceUID".to_string(), String::new()),
    ];

    if policy.match_modality && !current.modality.is_empty() {
        keys.push(("ModalitiesInStudy".to_string(), current.modality.clone()));
    } else {
        keys.push(("ModalitiesInStudy".to_string(), String::new()));
    }

    if let Some(curr_days) = parse_yyyymmdd_days(&current.study_date) {
        let start_days = curr_days.saturating_sub(policy.lookback_days as i64);
        let range = format!(
            "{}-{}",
            format_days_yyyymmdd(start_days),
            current.study_date.trim()
        );
        keys.push(("StudyDate".to_string(), range));
    } else {
        keys.push(("StudyDate".to_string(), String::new()));
    }

    keys
}

fn parse_yyyymmdd_days(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.len() != 8 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i64 = t[0..4].parse().ok()?;
    let m: i64 = t[4..6].parse().ok()?;
    let d: i64 = t[6..8].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant civil-from-days / days-from-civil algorithm.
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn format_days_yyyymmdd(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y_out = y + if m <= 2 { 1 } else { 0 };
    format!("{y_out:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn study(uid: &str, patient: &str, date: &str, mod_str: &str, body: &str) -> StudyCandidate {
        StudyCandidate {
            study_instance_uid: uid.to_string(),
            patient_id: patient.to_string(),
            study_date: date.to_string(),
            modality: mod_str.to_string(),
            body_part: body.to_string(),
        }
    }

    #[test]
    fn selects_sorted_deduplicated_priors_within_lookback() {
        let current = study("1.2.99", "PAT-1", "20260601", "MG", "BREAST");
        let candidates = vec![
            study("1.2.99", "PAT-1", "20260601", "MG", "BREAST"), // current study excluded
            study("1.2.10", "PAT-1", "20260115", "MG", "BREAST"),
            study("1.2.10", "PAT-1", "20260115", "MG", "BREAST"), // duplicate UID
            study("1.2.20", "PAT-1", "20260410", "MG", "BREAST"),
            study("1.2.05", "PAT-1", "20240101", "MG", "BREAST"), // outside 365d window
            study("1.2.30", "PAT-1", "20260301", "CT", "CHEST"),  // wrong modality & body part
            study("1.2.40", "PAT-2", "20260501", "MG", "BREAST"), // wrong patient
            study("1.2.25", "PAT-1", "20260501", "MG", "BREAST"),
        ];

        let policy = PrefetchPolicy {
            max_priors: 2,
            lookback_days: 365,
            match_modality: true,
            match_body_part: true,
        };
        let plan = select_prior_studies(&current, &candidates, &policy);
        assert_eq!(plan.current_study_uid, "1.2.99");
        assert_eq!(plan.selected_prior_uids, vec!["1.2.25", "1.2.20"]);
    }

    #[test]
    fn relaxes_modality_and_body_part_when_disabled() {
        let current = study("1.2.99", "PAT-1", "20260601", "CT", "HEAD");
        let candidates = vec![study("1.2.15", "PAT-1", "20260201", "MR", "BRAIN")];
        let policy = PrefetchPolicy {
            max_priors: 3,
            lookback_days: 365,
            match_modality: false,
            match_body_part: false,
        };
        let plan = select_prior_studies(&current, &candidates, &policy);
        assert_eq!(plan.selected_prior_uids, vec!["1.2.15"]);
    }

    #[test]
    fn builds_study_root_find_keys_with_date_range() {
        let current = study("1.2.99", "PAT-1", "20260301", "CT", "HEAD");
        let policy = PrefetchPolicy {
            max_priors: 2,
            lookback_days: 30,
            match_modality: true,
            match_body_part: true,
        };
        let keys = build_prior_find_keys(&current, &policy);
        assert!(keys.contains(&("PatientID".to_string(), "PAT-1".to_string())));
        assert!(keys.contains(&("ModalitiesInStudy".to_string(), "CT".to_string())));
        assert!(keys.contains(&("StudyDate".to_string(), "20260130-20260301".to_string())));
    }
}

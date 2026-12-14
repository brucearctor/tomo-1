use std::collections::BTreeSet;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use serde::{Deserialize, Serialize};

use crate::dimse::{
    send_c_find_to_destination, send_c_move_to_destination, DimseOutboundTlsConfig,
    STUDY_ROOT_QR_FIND_UID, STUDY_ROOT_QR_MOVE_UID,
};
use crate::store::{DicomLanceStore, SeriesSummary};

/// Policy governing prior-study prefetch selection before longitudinal inference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Server-wide automatic & manual prior-study prefetch configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchConfig {
    pub enabled: bool,
    pub source_ae: Option<String>,
    pub move_destination_ae: Option<String>,
    pub policy: PrefetchPolicy,
}

/// Candidate prior study metadata returned by a Query/Retrieve index (e.g. C-FIND).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudyCandidate {
    pub study_instance_uid: String,
    pub patient_id: String,
    pub study_date: String,
    pub modality: String,
    pub body_part: String,
}

/// Result of applying a [`PrefetchPolicy`] to candidate prior studies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchPlan {
    pub current_study_uid: String,
    pub selected_prior_uids: Vec<String>,
}

/// Per-prior DIMSE `C-MOVE` transfer outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchPriorOutcome {
    pub study_instance_uid: String,
    pub status_hex: String,
    pub completed: u16,
    pub failed: u16,
    pub warning: u16,
    pub succeeded: bool,
}

/// Summary returned by [`execute_prior_prefetch`] and `POST /api/studies/{study}/prefetch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchExecutionReport {
    pub current_study_uid: String,
    pub source_ae: String,
    pub move_destination_ae: String,
    pub dry_run: bool,
    pub candidates_found: usize,
    pub selected_prior_uids: Vec<String>,
    pub already_local_uids: Vec<String>,
    pub moved_priors: Vec<PrefetchPriorOutcome>,
    pub total_completed_subops: usize,
    pub total_failed_subops: usize,
}

fn modality_matches(current_mod: &str, candidate_modalities: &str) -> bool {
    let curr = current_mod.trim();
    if curr.is_empty() {
        return true;
    }
    candidate_modalities
        .split('\\')
        .map(str::trim)
        .any(|m| !m.is_empty() && m.eq_ignore_ascii_case(curr))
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
        if policy.match_modality && !modality_matches(&current.modality, &cand.modality) {
            continue;
        }
        if policy.match_body_part
            && !current.body_part.is_empty()
            && !cand.body_part.is_empty()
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

/// Builds an outbound DICOM Study-Root `C-FIND` query object for candidate priors.
pub fn build_prior_cfind_dataset(
    current: &StudyCandidate,
    policy: &PrefetchPolicy,
) -> InMemDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    for (name, val) in build_prior_find_keys(current, policy) {
        let (tag, vr) = match name.as_str() {
            "QueryRetrieveLevel" => (tags::QUERY_RETRIEVE_LEVEL, VR::CS),
            "PatientID" => (tags::PATIENT_ID, VR::LO),
            "StudyInstanceUID" => (tags::STUDY_INSTANCE_UID, VR::UI),
            "ModalitiesInStudy" => (tags::MODALITIES_IN_STUDY, VR::CS),
            "StudyDate" => (tags::STUDY_DATE, VR::DA),
            _ => continue,
        };
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    }
    // Request BodyPartExamined as a return key when the remote peer supports it.
    obj.put_element(DataElement::new(
        tags::BODY_PART_EXAMINED,
        VR::CS,
        PrimitiveValue::from(""),
    ));
    obj
}

fn extract_dicom_str(obj: &InMemDicomObject, tag: Tag) -> String {
    let Ok(Some(elem)) = obj.element_opt(tag) else {
        return String::new();
    };
    match elem.value().primitive() {
        Some(PrimitiveValue::Strs(vals)) => vals
            .iter()
            .map(|s| s.trim().trim_end_matches('\0').trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\\"),
        _ => elem
            .to_str()
            .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
            .unwrap_or_default(),
    }
}

/// Converts Study-Root `C-FIND` response datasets into [`StudyCandidate`] records.
pub fn candidates_from_cfind_matches(matches: &[InMemDicomObject]) -> Vec<StudyCandidate> {
    matches
        .iter()
        .filter_map(|obj| {
            let study_uid = extract_dicom_str(obj, tags::STUDY_INSTANCE_UID);
            if study_uid.is_empty() {
                return None;
            }
            let modalities = {
                let multi = extract_dicom_str(obj, tags::MODALITIES_IN_STUDY);
                if multi.is_empty() {
                    extract_dicom_str(obj, tags::MODALITY)
                } else {
                    multi
                }
            };
            Some(StudyCandidate {
                study_instance_uid: study_uid,
                patient_id: extract_dicom_str(obj, tags::PATIENT_ID),
                study_date: extract_dicom_str(obj, tags::STUDY_DATE),
                modality: modalities,
                body_part: extract_dicom_str(obj, tags::BODY_PART_EXAMINED),
            })
        })
        .collect()
}

/// Derives a [`StudyCandidate`] from a study's series rows, preferring non-derived imaging series.
pub fn study_candidate_from_series(rows: &[SeriesSummary]) -> Option<StudyCandidate> {
    let primary = rows
        .iter()
        .find(|r| !matches!(r.modality.trim().to_ascii_uppercase().as_str(), "SR" | "SEG" | "PR"))
        .or_else(|| rows.first())?;
    Some(StudyCandidate {
        study_instance_uid: primary.study_instance_uid.clone(),
        patient_id: primary.patient_id.clone(),
        study_date: primary.study_date.clone(),
        modality: primary.modality.clone(),
        body_part: primary.body_part_examined.clone(),
    })
}

/// Queries `source_ae` via Study-Root `C-FIND`, filters local already-ingested priors, and
/// optionally pulls missing priors to `move_destination_ae` via Study-Root `C-MOVE`.
#[allow(clippy::too_many_arguments)]
pub async fn execute_prior_prefetch(
    store: &DicomLanceStore,
    current: &StudyCandidate,
    source_ae: &str,
    source_dest_spec: &str,
    calling_ae: &str,
    move_destination_ae: &str,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
    policy: &PrefetchPolicy,
    dry_run: bool,
) -> Result<PrefetchExecutionReport, String> {
    execute_prior_prefetch_with_guard(
        store,
        current,
        source_ae,
        source_dest_spec,
        calling_ae,
        move_destination_ae,
        outbound_tls,
        policy,
        dry_run,
        None,
    )
    .await
}

/// Same as [`execute_prior_prefetch`], recording selected missing prior UIDs in `prefetched_guard`
/// immediately before initiating `C-MOVE` transfers so inbound `C-STORE` ingests do not loop.
#[allow(clippy::too_many_arguments)]
pub async fn execute_prior_prefetch_with_guard(
    store: &DicomLanceStore,
    current: &StudyCandidate,
    source_ae: &str,
    source_dest_spec: &str,
    calling_ae: &str,
    move_destination_ae: &str,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
    policy: &PrefetchPolicy,
    dry_run: bool,
    prefetched_guard: Option<&std::sync::RwLock<BTreeSet<String>>>,
) -> Result<PrefetchExecutionReport, String> {
    let query_ds = build_prior_cfind_dataset(current, policy);
    let cfind_matches = send_c_find_to_destination(
        source_dest_spec,
        calling_ae,
        source_ae,
        STUDY_ROOT_QR_FIND_UID,
        &query_ds,
        outbound_tls,
    )
    .await
    .map_err(|e| format!("prior study C-FIND against {source_ae} failed: {e}"))?;

    let candidates = candidates_from_cfind_matches(&cfind_matches);
    let candidates_found = candidates.len();
    let plan = select_prior_studies(current, &candidates, policy);

    let local_rows = store
        .query_series_rows(
            None,
            None,
            (!current.patient_id.trim().is_empty()).then_some(current.patient_id.trim()),
        )
        .await
        .map_err(|e| format!("failed querying local Lance series before prefetch: {e}"))?;
    let local_study_uids: BTreeSet<String> = local_rows
        .into_iter()
        .map(|row| row.study_instance_uid)
        .collect();

    let mut already_local_uids = Vec::new();
    let mut missing_uids = Vec::new();
    for uid in &plan.selected_prior_uids {
        if local_study_uids.contains(uid) {
            already_local_uids.push(uid.clone());
        } else {
            missing_uids.push(uid.clone());
        }
    }

    let mut moved_priors = Vec::new();
    let mut total_completed_subops = 0usize;
    let mut total_failed_subops = 0usize;

    if !dry_run {
        if let Some(guard) = prefetched_guard {
            if let Ok(mut seen) = guard.write() {
                for uid in &missing_uids {
                    seen.insert(uid.clone());
                }
            }
        }
        for prior_uid in missing_uids {
            let move_res = send_c_move_to_destination(
                source_dest_spec,
                calling_ae,
                source_ae,
                move_destination_ae,
                STUDY_ROOT_QR_MOVE_UID,
                &[
                    (tags::QUERY_RETRIEVE_LEVEL, "STUDY"),
                    (tags::STUDY_INSTANCE_UID, prior_uid.as_str()),
                ],
                outbound_tls,
            )
            .await
            .map_err(|e| {
                format!("prior study C-MOVE for {prior_uid} from {source_ae} failed: {e}")
            })?;

            let succeeded = move_res.status == 0x0000 || move_res.status == 0xB000;
            total_completed_subops += move_res.completed as usize;
            total_failed_subops += move_res.failed as usize;
            moved_priors.push(PrefetchPriorOutcome {
                study_instance_uid: prior_uid,
                status_hex: format!("0x{:04X}", move_res.status),
                completed: move_res.completed,
                failed: move_res.failed,
                warning: move_res.warning,
                succeeded,
            });
        }
    }

    Ok(PrefetchExecutionReport {
        current_study_uid: current.study_instance_uid.clone(),
        source_ae: source_ae.to_string(),
        move_destination_ae: move_destination_ae.to_string(),
        dry_run,
        candidates_found,
        selected_prior_uids: plan.selected_prior_uids,
        already_local_uids,
        moved_priors,
        total_completed_subops,
        total_failed_subops,
    })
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

    #[test]
    fn matches_multivalued_modalities_and_tolerates_missing_candidate_body_part() {
        let current = study("1.2.99", "PAT-1", "20260601", "CT", "CHEST");
        let candidates = vec![
            study("1.2.10", "PAT-1", "20260301", "CT\\SR", ""), // multi-valued modalities + blank body part
            study("1.2.11", "PAT-1", "20260401", "CT\\SEG", "ABDOMEN"), // mismatched body part excluded
        ];
        let plan = select_prior_studies(&current, &candidates, &PrefetchPolicy::default());
        assert_eq!(plan.selected_prior_uids, vec!["1.2.10"]);
    }

    #[test]
    fn builds_cfind_dataset_and_parses_candidates() {
        let current = study("1.2.99", "PAT-7", "20260501", "MR", "BRAIN");
        let ds = build_prior_cfind_dataset(&current, &PrefetchPolicy::default());

        let mut hit = ds;
        hit.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.88"),
        ));
        hit.put_element(DataElement::new(
            tags::MODALITIES_IN_STUDY,
            VR::CS,
            PrimitiveValue::from("MR\\SEG"),
        ));
        hit.put_element(DataElement::new(
            tags::STUDY_DATE,
            VR::DA,
            PrimitiveValue::from("20260115"),
        ));
        hit.put_element(DataElement::new(
            tags::BODY_PART_EXAMINED,
            VR::CS,
            PrimitiveValue::from("BRAIN"),
        ));

        let parsed = candidates_from_cfind_matches(&[hit]);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].study_instance_uid, "1.2.88");
        assert_eq!(parsed[0].patient_id, "PAT-7");
        assert_eq!(parsed[0].modality, "MR\\SEG");
        assert_eq!(parsed[0].body_part, "BRAIN");
    }

    #[test]
    fn study_candidate_from_series_prefers_primary_imaging_series() {
        let sr = SeriesSummary {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.1".to_string(),
            patient_id: "PAT-9".to_string(),
            study_date: "20260601".to_string(),
            modality: "SR".to_string(),
            body_part_examined: String::new(),
            ..Default::default()
        };
        let ct = SeriesSummary {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.2".to_string(),
            patient_id: "PAT-9".to_string(),
            study_date: "20260601".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            ..Default::default()
        };
        let cand = study_candidate_from_series(&[sr, ct]).expect("candidate");
        assert_eq!(cand.modality, "CT");
        assert_eq!(cand.body_part, "CHEST");
    }
}

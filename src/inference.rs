use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::nifti::{
    compute_ras_affine, decode_nifti_volume, encode_nifti_volume, slice_to_rescaled_f32,
    DecodedNiftiVolume, NiftiError, NiftiSliceInput, DT_UINT8,
};
use crate::store::SeriesSummary;

pub const MODEL_CT_NODULE: &str = "ct-nodule-detector-v1";
pub const MODEL_MR_HYPERINTENSITY: &str = "mr-hyperintensity-seg-v1";
pub const MODEL_RADIOMICS_QC: &str = "radiomics-qc-v1";
pub const MODEL_HTTP_REMOTE: &str = "http-nifti-remote";

#[derive(Debug, thiserror::Error)]
pub enum InferenceError {
    #[error("bad inference request: {0}")]
    BadRequest(String),
    #[error("unknown inference model: {0}")]
    UnknownModel(String),
    #[error("remote inference endpoint failed: {0}")]
    RemoteFailed(String),
    #[error("volume decoding failed: {0}")]
    Volume(Box<NiftiError>),
}

impl From<NiftiError> for InferenceError {
    fn from(err: NiftiError) -> Self {
        Self::Volume(Box::new(err))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceModelKind {
    BuiltinCpu,
    HttpNifti,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceModelDescriptor {
    pub id: String,
    pub name: String,
    pub kind: InferenceModelKind,
    pub modalities: Vec<String>,
    pub description: String,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InferenceConfig {
    pub remote_url: Option<String>,
    pub remote_token: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct InferenceRequest {
    pub model_id: Option<String>,
    pub workitem_uid: Option<String>,
    pub min_hu: Option<f64>,
    pub max_hu: Option<f64>,
    pub z_threshold: Option<f64>,
    pub segment_label: Option<String>,
    pub create_seg: Option<bool>,
    pub create_sr: Option<bool>,
    pub deidentify: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectedFinding {
    pub label: String,
    pub voxel_count: usize,
    pub volume_mm3: f64,
    pub max_diameter_mm: f64,
    pub mean_value: f64,
    pub std_dev: f64,
    pub centroid_z_mm: f64,
    pub slice_index: usize,
}

#[derive(Debug, Clone)]
pub struct InferenceRunResult {
    pub model_id: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub findings: Vec<DetectedFinding>,
    pub dims: [usize; 3],
    pub mask_volume_u8: Option<Vec<u8>>,
    pub summary_text: String,
    pub execution_ms: u64,
}

pub fn available_models(cfg: &InferenceConfig) -> Vec<InferenceModelDescriptor> {
    let mut models = vec![
        InferenceModelDescriptor {
            id: MODEL_CT_NODULE.to_string(),
            name: "CT Pulmonary Nodule & Lesion Detector (CPU)".to_string(),
            kind: InferenceModelKind::BuiltinCpu,
            modalities: vec!["CT".to_string()],
            description: "3D attenuation-windowed connected-component lesion detector with RECIST diameter & volume quantification".to_string(),
            outputs: vec!["DICOM SEG".to_string(), "TID 1500 SR".to_string()],
        },
        InferenceModelDescriptor {
            id: MODEL_MR_HYPERINTENSITY.to_string(),
            name: "MR T2/FLAIR Hyperintensity Segmenter (CPU)".to_string(),
            kind: InferenceModelKind::BuiltinCpu,
            modalities: vec!["MR".to_string(), "PT".to_string()],
            description: "3D z-score hyperintensity focus segmenter emitting bit-packed DICOM SEG masks and quantitative findings".to_string(),
            outputs: vec!["DICOM SEG".to_string(), "TID 1500 SR".to_string()],
        },
        InferenceModelDescriptor {
            id: MODEL_RADIOMICS_QC.to_string(),
            name: "3D Radiomics & Volume QC Profiler (CPU)".to_string(),
            kind: InferenceModelKind::BuiltinCpu,
            modalities: vec!["CT".to_string(), "MR".to_string(), "PT".to_string(), "OT".to_string()],
            description: "Computes 3D intensity percentiles, SNR, and slice-spacing QC metrics recorded into a TID 1500 SR report".to_string(),
            outputs: vec!["TID 1500 SR".to_string()],
        },
    ];

    if cfg
        .remote_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
    {
        models.push(InferenceModelDescriptor {
            id: MODEL_HTTP_REMOTE.to_string(),
            name: "External HTTP NIfTI Inference Worker".to_string(),
            kind: InferenceModelKind::HttpNifti,
            modalities: vec!["CT".to_string(), "MR".to_string(), "PT".to_string()],
            description: "Streams .nii.gz volume to INFERENCE_URL and ingests returned segmentation masks / JSON findings".to_string(),
            outputs: vec!["DICOM SEG".to_string(), "TID 1500 SR".to_string()],
        });
    }

    models
}

pub fn select_model_id(
    series: &SeriesSummary,
    requested: Option<&str>,
    cfg: &InferenceConfig,
) -> Result<String, InferenceError> {
    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let valid = available_models(cfg).into_iter().any(|m| m.id == raw);
        if !valid {
            return Err(InferenceError::UnknownModel(raw.to_string()));
        }
        return Ok(raw.to_string());
    }
    match series.modality.trim().to_ascii_uppercase().as_str() {
        "CT" => Ok(MODEL_CT_NODULE.to_string()),
        "MR" | "PT" => Ok(MODEL_MR_HYPERINTENSITY.to_string()),
        _ => Ok(MODEL_RADIOMICS_QC.to_string()),
    }
}

struct VolumeBuffer {
    dims: [usize; 3],
    spacing: [f64; 3],
    voxels: Vec<f32>,
    slice_z_mm: Vec<f64>,
}

fn load_volume_buffer(slices: &[NiftiSliceInput]) -> Result<VolumeBuffer, InferenceError> {
    if slices.is_empty() {
        return Err(InferenceError::BadRequest(
            "series has no image frames for inference".to_string(),
        ));
    }
    let geom = compute_ras_affine(slices)?;
    let nx = geom.dims[0];
    let ny = geom.dims[1];
    let nz = geom.dims[2];
    let slice_len = nx
        .checked_mul(ny)
        .ok_or_else(|| InferenceError::BadRequest("frame dimensions overflow".to_string()))?;
    let total = slice_len
        .checked_mul(nz)
        .ok_or_else(|| InferenceError::BadRequest("volume dimensions overflow".to_string()))?;

    let mut voxels = Vec::with_capacity(total);
    let mut slice_z_mm = Vec::with_capacity(nz);
    for s in slices {
        if s.samples_per_pixel != 1 {
            return Err(InferenceError::BadRequest(format!(
                "AI inference requires single-channel grayscale frames (got samples_per_pixel={})",
                s.samples_per_pixel
            )));
        }
        let rescaled = slice_to_rescaled_f32(s)?;
        voxels.extend_from_slice(&rescaled);
        slice_z_mm.push(s.ipp[2]);
    }

    let spacing = [
        f64::from(geom.pixdim[0]).abs().max(0.1),
        f64::from(geom.pixdim[1]).abs().max(0.1),
        f64::from(geom.pixdim[2]).abs().max(0.1),
    ];

    Ok(VolumeBuffer {
        dims: [nx, ny, nz],
        spacing,
        voxels,
        slice_z_mm,
    })
}

struct ComponentInfo {
    indices: Vec<usize>,
    touches_border: bool,
    finding: DetectedFinding,
}

fn find_connected_components_3d(
    vol: &VolumeBuffer,
    foreground: &[bool],
    base_label: &str,
    min_voxels: usize,
) -> Vec<ComponentInfo> {
    let [nx, ny, nz] = vol.dims;
    let slice_len = nx * ny;
    let total = slice_len * nz;
    let mut visited = vec![false; total];
    let mut queue = VecDeque::new();
    let mut components = Vec::new();

    for start in 0..total {
        if !foreground[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        queue.push_back(start);
        let mut indices = Vec::new();
        let mut touches_border = false;

        let mut min_x = nx;
        let mut max_x = 0usize;
        let mut min_y = ny;
        let mut max_y = 0usize;
        let mut min_z = nz;
        let mut max_z = 0usize;
        let mut sum_val = 0.0f64;
        let mut sum_z_idx = 0.0f64;

        while let Some(idx) = queue.pop_front() {
            indices.push(idx);
            let z = idx / slice_len;
            let rem = idx % slice_len;
            let y = rem / nx;
            let x = rem % nx;

            if x == 0 || x + 1 == nx || y == 0 || y + 1 == ny {
                touches_border = true;
            }
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            min_z = min_z.min(z);
            max_z = max_z.max(z);

            let val = f64::from(vol.voxels[idx]);
            sum_val += val;
            sum_z_idx += z as f64;

            if x > 0 {
                let nb = idx - 1;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
            if x + 1 < nx {
                let nb = idx + 1;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
            if y > 0 {
                let nb = idx - nx;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
            if y + 1 < ny {
                let nb = idx + nx;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
            if z > 0 {
                let nb = idx - slice_len;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
            if z + 1 < nz {
                let nb = idx + slice_len;
                if foreground[nb] && !visited[nb] {
                    visited[nb] = true;
                    queue.push_back(nb);
                }
            }
        }

        if indices.len() < min_voxels {
            continue;
        }

        let count = indices.len() as f64;
        let mean_value = sum_val / count;
        let mut sq = 0.0f64;
        for &i in &indices {
            let d = f64::from(vol.voxels[i]) - mean_value;
            sq += d * d;
        }
        let std_dev = (sq / count).sqrt();

        let dx = ((max_x - min_x + 1) as f64) * vol.spacing[0];
        let dy = ((max_y - min_y + 1) as f64) * vol.spacing[1];
        let dz = ((max_z - min_z + 1) as f64) * vol.spacing[2];
        let max_diameter_mm = dx.max(dy).max(dz);
        let voxel_vol_mm3 = vol.spacing[0] * vol.spacing[1] * vol.spacing[2];
        let volume_mm3 = count * voxel_vol_mm3;
        let centroid_z_idx = (sum_z_idx / count).round().clamp(0.0, (nz - 1) as f64) as usize;
        let centroid_z_mm = vol.slice_z_mm[centroid_z_idx];

        components.push(ComponentInfo {
            indices,
            touches_border,
            finding: DetectedFinding {
                label: base_label.to_string(),
                voxel_count: count as usize,
                volume_mm3,
                max_diameter_mm,
                mean_value,
                std_dev,
                centroid_z_mm,
                slice_index: centroid_z_idx,
            },
        });
    }

    components
}

fn summarize_stats(voxels: &[f32]) -> (f64, f64, f64, f64, f64, f64) {
    let mut vals: Vec<f64> = voxels
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .map(f64::from)
        .collect();
    if vals.is_empty() {
        return (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    let min = vals[0];
    let max = vals[n - 1];
    let p5 = vals[((n - 1) as f64 * 0.05).floor() as usize];
    let p95 = vals[((n - 1) as f64 * 0.95).floor() as usize];
    let mean = vals.iter().sum::<f64>() / (n as f64);
    let var = vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / (n as f64);
    (min, max, mean, var.sqrt(), p5, p95)
}

fn select_top_components(mut components: Vec<ComponentInfo>, label_prefix: &str) -> Vec<ComponentInfo> {
    let any_interior = components.iter().any(|c| !c.touches_border);
    if any_interior {
        components.retain(|c| !c.touches_border);
    }
    components.sort_by_key(|b| std::cmp::Reverse(b.indices.len()));
    components.truncate(3);
    let total_kept = components.len();
    for (idx, comp) in components.iter_mut().enumerate() {
        comp.finding.label = if total_kept == 1 {
            label_prefix.to_string()
        } else {
            format!("{label_prefix} #{}", idx + 1)
        };
    }
    components
}

pub fn run_builtin_inference(
    series: &SeriesSummary,
    slices: &[NiftiSliceInput],
    req: &InferenceRequest,
    cfg: &InferenceConfig,
) -> Result<InferenceRunResult, InferenceError> {
    let started = Instant::now();
    let model_id = select_model_id(series, req.model_id.as_deref(), cfg)?;
    let vol = load_volume_buffer(slices)?;
    let total = vol.voxels.len();
    let (min_v, max_v, mean_v, std_v, p5_v, p95_v) = summarize_stats(&vol.voxels);

    match model_id.as_str() {
        MODEL_CT_NODULE => {
            let min_hu = req.min_hu.unwrap_or(-350.0);
            let max_hu = req.max_hu.unwrap_or(350.0);
            if !min_hu.is_finite() || !max_hu.is_finite() || min_hu >= max_hu {
                return Err(InferenceError::BadRequest(
                    "invalid min_hu/max_hu bounds".to_string(),
                ));
            }
            let base_label = req
                .segment_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI Candidate Lesion");

            let mut fg: Vec<bool> = vol
                .voxels
                .iter()
                .map(|&v| {
                    let f = f64::from(v);
                    f >= min_hu && f <= max_hu
                })
                .collect();

            let mut min_vox = if total >= 256 { 4 } else { 1 };
            let mut components = find_connected_components_3d(&vol, &fg, base_label, min_vox);

            if components.is_empty() && std_v > 1e-3 {
                let adaptive_thresh = mean_v + req.z_threshold.unwrap_or(1.5) * std_v;
                fg = vol
                    .voxels
                    .iter()
                    .map(|&v| f64::from(v) >= adaptive_thresh)
                    .collect();
                min_vox = if total >= 256 { 3 } else { 1 };
                components = find_connected_components_3d(&vol, &fg, base_label, min_vox);
            }

            let chosen = select_top_components(components, base_label);
            let mut mask = vec![0u8; total];
            let mut findings = Vec::with_capacity(chosen.len());
            for (i, comp) in chosen.into_iter().enumerate() {
                let seg_val = (i + 1) as u8;
                for idx in comp.indices {
                    mask[idx] = seg_val;
                }
                findings.push(comp.finding);
            }

            let has_fg = mask.iter().any(|&v| v > 0);
            let summary_text = if findings.is_empty() {
                format!(
                    "{MODEL_CT_NODULE}: 0 focal lesions detected in CT range [{min_hu:.0}, {max_hu:.0}] HU (mean {mean_v:.1} HU)."
                )
            } else {
                let lead = &findings[0];
                format!(
                    "{MODEL_CT_NODULE}: detected {} candidate region(s); lead {} diameter {:.1} mm, volume {:.1} mm3, mean {:.1} HU at z = {:.1} mm.",
                    findings.len(),
                    lead.label,
                    lead.max_diameter_mm,
                    lead.volume_mm3,
                    lead.mean_value,
                    lead.centroid_z_mm,
                )
            };

            Ok(InferenceRunResult {
                model_id,
                study_instance_uid: series.study_instance_uid.clone(),
                series_instance_uid: series.series_instance_uid.clone(),
                findings,
                dims: vol.dims,
                mask_volume_u8: has_fg.then_some(mask),
                summary_text,
                execution_ms: started.elapsed().as_millis() as u64,
            })
        }
        MODEL_MR_HYPERINTENSITY => {
            let z_thresh = req.z_threshold.unwrap_or(2.0);
            if !z_thresh.is_finite() || z_thresh <= 0.0 || z_thresh > 20.0 {
                return Err(InferenceError::BadRequest(
                    "z_threshold must be within (0, 20]".to_string(),
                ));
            }
            let base_label = req
                .segment_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("MR Hyperintensity Focus");

            let threshold = mean_v + z_thresh * std_v;
            let fg: Vec<bool> = if std_v > 1e-4 {
                vol.voxels
                    .iter()
                    .map(|&v| f64::from(v) >= threshold)
                    .collect()
            } else {
                vec![false; total]
            };

            let min_vox = if total >= 256 { 4 } else { 1 };
            let components = find_connected_components_3d(&vol, &fg, base_label, min_vox);
            let chosen = select_top_components(components, base_label);
            let mut mask = vec![0u8; total];
            let mut findings = Vec::with_capacity(chosen.len());
            for (i, comp) in chosen.into_iter().enumerate() {
                let seg_val = (i + 1) as u8;
                for idx in comp.indices {
                    mask[idx] = seg_val;
                }
                findings.push(comp.finding);
            }
            let has_fg = mask.iter().any(|&v| v > 0);
            let summary_text = if findings.is_empty() {
                format!(
                    "{MODEL_MR_HYPERINTENSITY}: no hyperintense foci above mean + {z_thresh:.1} SD ({threshold:.1})."
                )
            } else {
                let lead = &findings[0];
                format!(
                    "{MODEL_MR_HYPERINTENSITY}: detected {} hyperintense focus/foci; lead {} diameter {:.1} mm, volume {:.1} mm3 at z = {:.1} mm.",
                    findings.len(),
                    lead.label,
                    lead.max_diameter_mm,
                    lead.volume_mm3,
                    lead.centroid_z_mm,
                )
            };

            Ok(InferenceRunResult {
                model_id,
                study_instance_uid: series.study_instance_uid.clone(),
                series_instance_uid: series.series_instance_uid.clone(),
                findings,
                dims: vol.dims,
                mask_volume_u8: has_fg.then_some(mask),
                summary_text,
                execution_ms: started.elapsed().as_millis() as u64,
            })
        }
        MODEL_RADIOMICS_QC => {
            let [nx, ny, nz] = vol.dims;
            let volume_mm3 =
                (total as f64) * vol.spacing[0] * vol.spacing[1] * vol.spacing[2];
            let max_diameter_mm = ((nx as f64) * vol.spacing[0])
                .max((ny as f64) * vol.spacing[1])
                .max((nz as f64) * vol.spacing[2]);
            let mid_z = vol.slice_z_mm[nz / 2];
            let snr = if std_v > 1e-6 { mean_v / std_v } else { 0.0 };
            let summary_text = format!(
                "{MODEL_RADIOMICS_QC}: {nx}x{ny}x{nz} volume ({:.1}x{:.1}x{:.1} mm), range [{min_v:.1}, {max_v:.1}], P5..P95 [{p5_v:.1}, {p95_v:.1}], mean {mean_v:.1} ± {std_v:.1}, SNR {snr:.2}.",
                vol.spacing[0], vol.spacing[1], vol.spacing[2],
            );
            let finding = DetectedFinding {
                label: "Radiomics Whole-Volume QC".to_string(),
                voxel_count: total,
                volume_mm3,
                max_diameter_mm,
                mean_value: mean_v,
                std_dev: std_v,
                centroid_z_mm: mid_z,
                slice_index: nz / 2,
            };

            Ok(InferenceRunResult {
                model_id,
                study_instance_uid: series.study_instance_uid.clone(),
                series_instance_uid: series.series_instance_uid.clone(),
                findings: vec![finding],
                dims: vol.dims,
                mask_volume_u8: None,
                summary_text,
                execution_ms: started.elapsed().as_millis() as u64,
            })
        }
        other => Err(InferenceError::UnknownModel(other.to_string())),
    }
}

#[derive(Debug, Deserialize)]
struct RemoteJsonResponse {
    #[serde(default)]
    summary_text: Option<String>,
    #[serde(default)]
    findings: Vec<DetectedFinding>,
}

pub async fn execute_inference(
    cfg: &InferenceConfig,
    series: SeriesSummary,
    slices: Vec<NiftiSliceInput>,
    req: InferenceRequest,
) -> Result<InferenceRunResult, InferenceError> {
    let model_id = select_model_id(&series, req.model_id.as_deref(), cfg)?;
    if model_id != MODEL_HTTP_REMOTE {
        let cfg_clone = cfg.clone();
        return tokio::task::spawn_blocking(move || {
            run_builtin_inference(&series, &slices, &req, &cfg_clone)
        })
        .await
        .map_err(|e| InferenceError::RemoteFailed(e.to_string()))?;
    }

    let endpoint = cfg
        .remote_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| InferenceError::UnknownModel(MODEL_HTTP_REMOTE.to_string()))?
        .to_string();

    let started = Instant::now();
    let vol_dims = [
        slices.first().map(|s| s.columns.max(0) as usize).unwrap_or(0),
        slices.first().map(|s| s.rows.max(0) as usize).unwrap_or(0),
        slices.len(),
    ];
    let nifti_payload = tokio::task::spawn_blocking(move || {
        let buf = load_volume_buffer(&slices)?;
        let nii = encode_nifti_volume(&slices, true)?;
        Ok::<_, InferenceError>((nii, buf))
    })
    .await
    .map_err(|e| InferenceError::RemoteFailed(e.to_string()))??;

    let (nii_gz, vol_buf) = nifti_payload;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
        .build()
        .map_err(|e| InferenceError::RemoteFailed(e.to_string()))?;

    let mut request = client
        .post(&endpoint)
        .header("content-type", "application/gzip")
        .header("x-study-instance-uid", &series.study_instance_uid)
        .header("x-series-instance-uid", &series.series_instance_uid)
        .header("x-modality", &series.modality)
        .body(nii_gz);
    if let Some(tok) = cfg.remote_token.as_deref().filter(|s| !s.trim().is_empty()) {
        request = request.bearer_auth(tok);
    }

    let resp = request
        .send()
        .await
        .map_err(|e| InferenceError::RemoteFailed(e.to_string()))?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| InferenceError::RemoteFailed(e.to_string()))?;

    if !status.is_success() {
        return Err(InferenceError::RemoteFailed(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&bytes)
        )));
    }

    if content_type.contains("application/json") {
        let parsed: RemoteJsonResponse = serde_json::from_slice(&bytes)
            .map_err(|e| InferenceError::RemoteFailed(format!("invalid remote JSON: {e}")))?;
        let summary_text = parsed.summary_text.unwrap_or_else(|| {
            format!(
                "{MODEL_HTTP_REMOTE}: returned {} finding(s) for {} / {}.",
                parsed.findings.len(),
                series.modality,
                series.series_description
            )
        });
        return Ok(InferenceRunResult {
            model_id,
            study_instance_uid: series.study_instance_uid,
            series_instance_uid: series.series_instance_uid,
            findings: parsed.findings,
            dims: vol_dims,
            mask_volume_u8: None,
            summary_text,
            execution_ms: started.elapsed().as_millis() as u64,
        });
    }

    let decoded_mask = tokio::task::spawn_blocking(move || decode_nifti_volume(&bytes))
        .await
        .map_err(|e| InferenceError::RemoteFailed(e.to_string()))??;
    if decoded_mask.dims != vol_buf.dims {
        return Err(InferenceError::BadRequest(format!(
            "remote mask dims {:?} do not match series dims {:?}",
            decoded_mask.dims, vol_buf.dims
        )));
    }
    let mask_u8: Vec<u8> = decoded_mask
        .voxels_f32
        .iter()
        .map(|&v| v.round().clamp(0.0, 255.0) as u8)
        .collect();
    let fg: Vec<bool> = mask_u8.iter().map(|&v| v > 0).collect();
    let base_label = req
        .segment_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Remote AI Mask");
    let components = find_connected_components_3d(&vol_buf, &fg, base_label, 1);
    let chosen = select_top_components(components, base_label);
    let findings: Vec<DetectedFinding> = chosen.into_iter().map(|c| c.finding).collect();
    let has_fg = mask_u8.iter().any(|&v| v > 0);
    let summary_text = format!(
        "{MODEL_HTTP_REMOTE}: imported external segmentation mask with {} detected region(s).",
        findings.len()
    );

    Ok(InferenceRunResult {
        model_id,
        study_instance_uid: series.study_instance_uid,
        series_instance_uid: series.series_instance_uid,
        findings,
        dims: vol_buf.dims,
        mask_volume_u8: has_fg.then_some(mask_u8),
        summary_text,
        execution_ms: started.elapsed().as_millis() as u64,
    })
}

/// Converts a compact `u8` mask volume returned by inference into a `DecodedNiftiVolume`
/// aligned to `dims = [cols, rows, nz]` for direct DICOM SEG encoding.
pub fn mask_u8_to_decoded_nifti(dims: [usize; 3], mask: Vec<u8>) -> DecodedNiftiVolume {
    DecodedNiftiVolume {
        dims,
        pixdim: [1.0, 1.0, 1.0],
        datatype: DT_UINT8,
        scl_slope: 1.0,
        scl_inter: 0.0,
        srow_x: [1.0, 0.0, 0.0, 0.0],
        srow_y: [0.0, 1.0, 0.0, 0.0],
        srow_z: [0.0, 0.0, 1.0, 0.0],
        voxels_f32: mask.into_iter().map(f32::from).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_series(modality: &str) -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.3.1".to_string(),
            series_instance_uid: "1.2.3.1.1".to_string(),
            patient_id: "PAT-AI".to_string(),
            patient_name: "Test^AI".to_string(),
            accession_number: "ACC-1".to_string(),
            study_date: "20261212".to_string(),
            study_description: "Thorax CT".to_string(),
            modality: modality.to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial 2mm".to_string(),
            instance_count: 6,
            frame_count: 6,
            rows: 16,
            columns: 16,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 2.0,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: true,
            sr_text: String::new(),
            cohort_tags: vec![],
            thumbnail_url: None,
            score: None,
            ..Default::default()
        }
    }

    fn make_synthetic_volume(modality: &str) -> Vec<NiftiSliceInput> {
        let mut out = Vec::new();
        for z in 0..6 {
            let mut bytes = Vec::with_capacity(16 * 16 * 2);
            for y in 0..16 {
                for x in 0..16 {
                    let is_lesion = (5..=8).contains(&x) && (6..=9).contains(&y) && (2..=4).contains(&z);
                    let raw: i16 = if modality == "CT" {
                        if is_lesion { 50 } else { -800 }
                    } else if is_lesion {
                        450
                    } else {
                        50
                    };
                    bytes.extend_from_slice(&raw.to_le_bytes());
                }
            }
            out.push(NiftiSliceInput {
                sop_instance_uid: format!("1.2.3.1.1.{z}"),
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                rows: 16,
                columns: 16,
                samples_per_pixel: 1,
                bits_allocated: 16,
                pixel_representation: 1,
                rescale_slope: 1.0,
                rescale_intercept: 0.0,
                pixel_spacing_row_mm: 1.0,
                pixel_spacing_col_mm: 1.0,
                slice_thickness: 2.0,
                ipp: [0.0, 0.0, f64::from(z) * 2.0],
                iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                bytes,
            });
        }
        out
    }

    #[test]
    fn ct_nodule_detector_finds_connected_3d_lesion_and_emits_mask() {
        let series = sample_series("CT");
        let slices = make_synthetic_volume("CT");
        let res = run_builtin_inference(&series, &slices, &InferenceRequest::default(), &InferenceConfig::default())
            .expect("ct inference should succeed");

        assert_eq!(res.model_id, MODEL_CT_NODULE);
        assert_eq!(res.findings.len(), 1);
        assert_eq!(res.findings[0].voxel_count, 4 * 4 * 3);
        assert!((res.findings[0].mean_value - 50.0).abs() < 1e-3);
        assert!((res.findings[0].volume_mm3 - 96.0).abs() < 1e-3);
        let mask = res.mask_volume_u8.expect("mask expected");
        assert_eq!(mask.iter().filter(|&&v| v == 1).count(), 48);
    }

    #[test]
    fn mr_hyperintensity_and_radiomics_qc_produce_consistent_metrics() {
        let mr_series = sample_series("MR");
        let mr_slices = make_synthetic_volume("MR");
        let mr_res = run_builtin_inference(&mr_series, &mr_slices, &InferenceRequest::default(), &InferenceConfig::default())
            .expect("mr inference should succeed");
        assert_eq!(mr_res.model_id, MODEL_MR_HYPERINTENSITY);
        assert_eq!(mr_res.findings.len(), 1);
        assert_eq!(mr_res.findings[0].voxel_count, 48);
        assert!(mr_res.mask_volume_u8.is_some());

        let qc_req = InferenceRequest {
            model_id: Some(MODEL_RADIOMICS_QC.to_string()),
            ..Default::default()
        };
        let qc_res = run_builtin_inference(&mr_series, &mr_slices, &qc_req, &InferenceConfig::default())
            .expect("radiomics qc should succeed");
        assert_eq!(qc_res.model_id, MODEL_RADIOMICS_QC);
        assert!(qc_res.mask_volume_u8.is_none());
        assert_eq!(qc_res.findings.len(), 1);
        assert_eq!(qc_res.findings[0].voxel_count, 16 * 16 * 6);
    }
}

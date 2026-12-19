import type { StudySummary } from '../api/client';

export interface CohortDistributionBin {
  label: string;
  count: number;
  frameCount: number;
  sharePct: number;
}

export interface NumericDistributionSummary {
  count: number;
  min: number;
  median: number;
  max: number;
}

export interface AcquisitionCohortRow {
  key: string;
  manufacturer: string;
  protocol: string;
  kernel: string;
  seriesCount: number;
  medianSliceMm: number | null;
  medianCtdiVol: number | null;
}

export interface CohortAnalyticsSummary {
  totalStudies: number;
  totalSeries: number;
  totalFrames: number;
  volumetricSeries: number;
  modalities: CohortDistributionBin[];
  bodyParts: CohortDistributionBin[];
  years: CohortDistributionBin[];
  tags: CohortDistributionBin[];
  manufacturers: CohortDistributionBin[];
  protocols: CohortDistributionBin[];
  institutions: CohortDistributionBin[];
  kernels: CohortDistributionBin[];
  sliceThicknessSummary: NumericDistributionSummary | null;
  ctdiVolSummary: NumericDistributionSummary | null;
  acquisitionRows: AcquisitionCohortRow[];
}

function round2(val: number): number {
  return Math.round(val * 100) / 100;
}

function summarizeNumeric(values: number[]): NumericDistributionSummary | null {
  const valid = values.filter((v) => Number.isFinite(v) && v > 0).sort((a, b) => a - b);
  if (valid.length === 0) return null;
  const mid = Math.floor(valid.length / 2);
  const median =
    valid.length % 2 === 1 ? valid[mid] : (valid[mid - 1] + valid[mid]) / 2;
  return {
    count: valid.length,
    min: round2(valid[0]),
    median: round2(median),
    max: round2(valid[valid.length - 1]),
  };
}

function toSortedBins(
  counts: Map<string, { count: number; frames: number }>,
  denominator: number,
  sortMode: 'count_desc' | 'label_asc',
  limit?: number,
): CohortDistributionBin[] {
  const denom = Math.max(1, denominator);
  const items: CohortDistributionBin[] = Array.from(counts.entries()).map(([label, entry]) => ({
    label,
    count: entry.count,
    frameCount: entry.frames,
    sharePct: Math.round((entry.count * 1000) / denom) / 10,
  }));

  items.sort((a, b) => {
    if (sortMode === 'label_asc') {
      return a.label.localeCompare(b.label);
    }
    if (b.count !== a.count) {
      return b.count - a.count;
    }
    return a.label.localeCompare(b.label);
  });

  return typeof limit === 'number' ? items.slice(0, limit) : items;
}

export function computeCohortAnalytics(studies: StudySummary[]): CohortAnalyticsSummary {
  let totalSeries = 0;
  let totalFrames = 0;
  let volumetricSeries = 0;
  let manufacturerTotal = 0;
  let protocolTotal = 0;
  let institutionTotal = 0;
  let kernelTotal = 0;

  const modalityCounts = new Map<string, { count: number; frames: number }>();
  const bodyPartCounts = new Map<string, { count: number; frames: number }>();
  const yearCounts = new Map<string, { count: number; frames: number }>();
  const tagCounts = new Map<string, { count: number; frames: number }>();
  const manufacturerCounts = new Map<string, { count: number; frames: number }>();
  const protocolCounts = new Map<string, { count: number; frames: number }>();
  const institutionCounts = new Map<string, { count: number; frames: number }>();
  const kernelCounts = new Map<string, { count: number; frames: number }>();
  const sliceValues: number[] = [];
  const ctdiValues: number[] = [];
  const acqGroups = new Map<
    string,
    {
      manufacturer: string;
      protocol: string;
      kernel: string;
      seriesCount: number;
      slices: number[];
      ctdis: number[];
    }
  >();

  const bump = (
    map: Map<string, { count: number; frames: number }>,
    key: string,
    frames: number,
  ) => {
    const prev = map.get(key);
    if (prev) {
      prev.count += 1;
      prev.frames += frames;
    } else {
      map.set(key, { count: 1, frames });
    }
  };

  for (const study of studies) {
    const yearMatch = /^(\d{4})/.exec((study.study_date ?? '').trim());
    const studyYear = yearMatch?.[1] ?? 'Unknown';
    let studyFrames = 0;

    for (const ser of study.series) {
      totalSeries += 1;
      const frames = Math.max(0, ser.frame_count ?? 0);
      totalFrames += frames;
      studyFrames += frames;
      if (ser.is_volumetric) {
        volumetricSeries += 1;
      }

      const mod = (ser.modality || 'OT').trim().toUpperCase();
      bump(modalityCounts, mod, frames);

      const bp = (ser.body_part_examined || '').trim().toUpperCase() || '(Unspecified)';
      bump(bodyPartCounts, bp, frames);

      for (const rawTag of ser.cohort_tags ?? []) {
        const clean = rawTag.trim();
        if (clean) {
          bump(tagCounts, clean, frames);
        }
      }

      const mfr = (ser.manufacturer ?? '').trim();
      const proto = (ser.protocol_name ?? '').trim();
      const inst = (ser.institution_name ?? '').trim();
      const kernel = (ser.convolution_kernel ?? '').trim();
      const sliceMm =
        typeof ser.slice_thickness_mm === 'number' &&
        Number.isFinite(ser.slice_thickness_mm) &&
        ser.slice_thickness_mm > 0
          ? ser.slice_thickness_mm
          : null;
      const ctdiVol =
        typeof ser.ctdi_vol === 'number' && Number.isFinite(ser.ctdi_vol) && ser.ctdi_vol > 0
          ? ser.ctdi_vol
          : null;

      if (mfr) {
        manufacturerTotal += 1;
        bump(manufacturerCounts, mfr, frames);
      }
      if (proto) {
        protocolTotal += 1;
        bump(protocolCounts, proto, frames);
      }
      if (inst) {
        institutionTotal += 1;
        bump(institutionCounts, inst, frames);
      }
      if (kernel) {
        kernelTotal += 1;
        bump(kernelCounts, kernel, frames);
      }
      if (sliceMm !== null) {
        sliceValues.push(sliceMm);
      }
      if (ctdiVol !== null) {
        ctdiValues.push(ctdiVol);
      }

      if (mfr || proto || kernel || sliceMm !== null || ctdiVol !== null) {
        const rowMfr = mfr || '(Unspecified)';
        const rowProto = proto || '(Unspecified)';
        const rowKernel = kernel || '—';
        const key = `${rowMfr}\0${rowProto}\0${rowKernel}`;
        let grp = acqGroups.get(key);
        if (!grp) {
          grp = {
            manufacturer: rowMfr,
            protocol: rowProto,
            kernel: rowKernel,
            seriesCount: 0,
            slices: [],
            ctdis: [],
          };
          acqGroups.set(key, grp);
        }
        grp.seriesCount += 1;
        if (sliceMm !== null) grp.slices.push(sliceMm);
        if (ctdiVol !== null) grp.ctdis.push(ctdiVol);
      }
    }

    bump(yearCounts, studyYear, studyFrames);
  }

  const acquisitionRows: AcquisitionCohortRow[] = Array.from(acqGroups.entries())
    .map(([key, grp]) => ({
      key,
      manufacturer: grp.manufacturer,
      protocol: grp.protocol,
      kernel: grp.kernel,
      seriesCount: grp.seriesCount,
      medianSliceMm: summarizeNumeric(grp.slices)?.median ?? null,
      medianCtdiVol: summarizeNumeric(grp.ctdis)?.median ?? null,
    }))
    .sort((a, b) => {
      if (b.seriesCount !== a.seriesCount) {
        return b.seriesCount - a.seriesCount;
      }
      return (
        a.manufacturer.localeCompare(b.manufacturer) ||
        a.protocol.localeCompare(b.protocol) ||
        a.kernel.localeCompare(b.kernel)
      );
    })
    .slice(0, 12);

  return {
    totalStudies: studies.length,
    totalSeries,
    totalFrames,
    volumetricSeries,
    modalities: toSortedBins(modalityCounts, totalSeries, 'count_desc'),
    bodyParts: toSortedBins(bodyPartCounts, totalSeries, 'count_desc', 8),
    years: toSortedBins(yearCounts, studies.length, 'label_asc', 10),
    tags: toSortedBins(tagCounts, totalSeries, 'count_desc', 10),
    manufacturers: toSortedBins(manufacturerCounts, manufacturerTotal, 'count_desc', 8),
    protocols: toSortedBins(protocolCounts, protocolTotal, 'count_desc', 8),
    institutions: toSortedBins(institutionCounts, institutionTotal, 'count_desc', 8),
    kernels: toSortedBins(kernelCounts, kernelTotal, 'count_desc', 8),
    sliceThicknessSummary: summarizeNumeric(sliceValues),
    ctdiVolSummary: summarizeNumeric(ctdiValues),
    acquisitionRows,
  };
}

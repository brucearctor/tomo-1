import type { StudySummary } from '../api/client';

export interface CohortDistributionBin {
  label: string;
  count: number;
  frameCount: number;
  sharePct: number;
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

  const modalityCounts = new Map<string, { count: number; frames: number }>();
  const bodyPartCounts = new Map<string, { count: number; frames: number }>();
  const yearCounts = new Map<string, { count: number; frames: number }>();
  const tagCounts = new Map<string, { count: number; frames: number }>();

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
    }

    bump(yearCounts, studyYear, studyFrames);
  }

  return {
    totalStudies: studies.length,
    totalSeries,
    totalFrames,
    volumetricSeries,
    modalities: toSortedBins(modalityCounts, totalSeries, 'count_desc'),
    bodyParts: toSortedBins(bodyPartCounts, totalSeries, 'count_desc', 8),
    years: toSortedBins(yearCounts, studies.length, 'label_asc', 10),
    tags: toSortedBins(tagCounts, totalSeries, 'count_desc', 10),
  };
}

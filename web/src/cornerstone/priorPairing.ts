import type { SeriesSummary, StudySummary } from '../api/client';

export function isPrimaryImagingSeries(s: SeriesSummary): boolean {
  return s.frame_count > 0 && s.modality !== 'SR' && s.modality !== 'SEG' && s.modality !== 'PR';
}

export function parseDicomDateUtcMs(yyyymmdd: string): number | null {
  const cleaned = yyyymmdd.trim();
  if (!/^\d{8}$/.test(cleaned)) {
    return null;
  }
  const year = Number.parseInt(cleaned.slice(0, 4), 10);
  const month = Number.parseInt(cleaned.slice(4, 6), 10);
  const day = Number.parseInt(cleaned.slice(6, 8), 10);
  if (year < 1900 || year > 2100 || month < 1 || month > 12 || day < 1 || day > 31) {
    return null;
  }
  const utc = Date.UTC(year, month - 1, day);
  const check = new Date(utc);
  if (
    check.getUTCFullYear() !== year ||
    check.getUTCMonth() + 1 !== month ||
    check.getUTCDate() !== day
  ) {
    return null;
  }
  return utc;
}

export function formatDicomDateIso(yyyymmdd: string): string {
  const cleaned = yyyymmdd.trim();
  if (parseDicomDateUtcMs(cleaned) !== null) {
    return `${cleaned.slice(0, 4)}-${cleaned.slice(4, 6)}-${cleaned.slice(6, 8)}`;
  }
  return cleaned || 'Undated';
}

export function computePriorDeltaDays(currentDate: string, priorDate: string): number | null {
  const currMs = parseDicomDateUtcMs(currentDate);
  const priorMs = parseDicomDateUtcMs(priorDate);
  if (currMs === null || priorMs === null || priorMs >= currMs) {
    return null;
  }
  return Math.round((currMs - priorMs) / 86_400_000);
}

export function formatPriorDeltaLabel(deltaDays: number | null, studyDateIso: string): string {
  if (deltaDays !== null && deltaDays > 0) {
    return `${studyDateIso} (-${deltaDays}d)`;
  }
  return studyDateIso;
}

export interface PriorSeriesMatch {
  series: SeriesSummary;
  studyDateIso: string;
  deltaDays: number | null;
  modalityMatch: boolean;
  bodyPartMatch: boolean;
}

function normalizeTrimmedLower(value: string): string {
  return value.trim().toLowerCase();
}

export function findPriorSeriesMatches(
  current: SeriesSummary,
  candidates: SeriesSummary[],
): PriorSeriesMatch[] {
  const patientId = normalizeTrimmedLower(current.patient_id);
  if (!patientId) {
    return [];
  }

  const currDateRaw = current.study_date.trim();
  const currMs = parseDicomDateUtcMs(currDateRaw);
  const currModality = normalizeTrimmedLower(current.modality);
  const currBodyPart = normalizeTrimmedLower(current.body_part_examined);

  const seenUids = new Set<string>();
  const matches: Array<{ match: PriorSeriesMatch; priorMs: number | null; priorDateRaw: string }> =
    [];

  for (const cand of candidates) {
    if (!isPrimaryImagingSeries(cand)) continue;
    if (cand.series_instance_uid === current.series_instance_uid) continue;
    if (cand.study_instance_uid === current.study_instance_uid) continue;
    if (normalizeTrimmedLower(cand.patient_id) !== patientId) continue;
    if (seenUids.has(cand.series_instance_uid)) continue;

    const priorDateRaw = cand.study_date.trim();
    const priorMs = parseDicomDateUtcMs(priorDateRaw);
    if (currMs !== null && priorMs !== null) {
      if (priorMs >= currMs) continue;
    } else {
      if (!currDateRaw || !priorDateRaw || priorDateRaw >= currDateRaw) {
        continue;
      }
    }

    seenUids.add(cand.series_instance_uid);
    const candModality = normalizeTrimmedLower(cand.modality);
    const candBodyPart = normalizeTrimmedLower(cand.body_part_examined);
    const modalityMatch = currModality !== '' && candModality === currModality;
    const bodyPartMatch = currBodyPart !== '' && candBodyPart === currBodyPart;

    matches.push({
      match: {
        series: cand,
        studyDateIso: formatDicomDateIso(priorDateRaw),
        deltaDays: computePriorDeltaDays(currDateRaw, priorDateRaw),
        modalityMatch,
        bodyPartMatch,
      },
      priorMs,
      priorDateRaw,
    });
  }

  matches.sort((a, b) => {
    if (a.match.modalityMatch !== b.match.modalityMatch) {
      return a.match.modalityMatch ? -1 : 1;
    }
    if (a.match.bodyPartMatch !== b.match.bodyPartMatch) {
      return a.match.bodyPartMatch ? -1 : 1;
    }
    if (a.priorMs !== null && b.priorMs !== null) {
      if (a.priorMs !== b.priorMs) {
        return b.priorMs - a.priorMs;
      }
    } else if (a.priorMs !== b.priorMs) {
      return a.priorMs !== null ? -1 : 1;
    } else if (a.priorDateRaw !== b.priorDateRaw) {
      return b.priorDateRaw.localeCompare(a.priorDateRaw);
    }
    if (a.match.series.is_volumetric !== b.match.series.is_volumetric) {
      return a.match.series.is_volumetric ? -1 : 1;
    }
    if (a.match.series.frame_count !== b.match.series.frame_count) {
      return b.match.series.frame_count - a.match.series.frame_count;
    }
    return a.match.series.series_instance_uid.localeCompare(b.match.series.series_instance_uid);
  });

  return matches.map((entry) => entry.match);
}

export function pickBestPriorForStudy(
  study: StudySummary,
  allImagingSeries: SeriesSummary[],
): { currentSeries: SeriesSummary; priorMatch: PriorSeriesMatch } | null {
  const candidates = study.series.filter(isPrimaryImagingSeries);
  if (candidates.length === 0) {
    return null;
  }

  const ordered = [...candidates].sort((a, b) => {
    if (a.is_volumetric !== b.is_volumetric) {
      return a.is_volumetric ? -1 : 1;
    }
    if (a.frame_count !== b.frame_count) {
      return b.frame_count - a.frame_count;
    }
    if (a.series_number !== b.series_number) {
      return a.series_number - b.series_number;
    }
    return a.series_instance_uid.localeCompare(b.series_instance_uid);
  });

  for (const currentSeries of ordered) {
    const matches = findPriorSeriesMatches(currentSeries, allImagingSeries);
    if (matches.length > 0) {
      return { currentSeries, priorMatch: matches[0] };
    }
  }
  return null;
}

import { describe, expect, it } from 'vitest';
import type { SeriesSummary, StudySummary } from '../api/client';
import {
  computePriorDeltaDays,
  findPriorSeriesMatches,
  formatDicomDateIso,
  formatPriorDeltaLabel,
  parseDicomDateUtcMs,
  pickBestPriorForStudy,
} from '../cornerstone/priorPairing';

function makeSeries(overrides: Partial<SeriesSummary> = {}): SeriesSummary {
  return {
    study_instance_uid: '1.2.3.100',
    series_instance_uid: '1.2.3.100.1',
    patient_id: 'PAT-LONG-1',
    patient_name: 'Longitudinal^Patient',
    accession_number: 'ACC-1',
    study_date: '20260615',
    study_description: 'Chest CT Follow-up',
    modality: 'CT',
    body_part_examined: 'CHEST',
    series_number: 1,
    series_description: 'Chest Axial 2mm',
    instance_count: 64,
    frame_count: 64,
    rows: 512,
    columns: 512,
    spacing_x_mm: 0.7,
    spacing_y_mm: 0.7,
    spacing_z_mm: 2.0,
    window_center_default: -600,
    window_width_default: 1500,
    is_volumetric: true,
    sr_text: '',
    cohort_tags: [],
    thumbnail_url: null,
    score: null,
    ...overrides,
  };
}

describe('Longitudinal Prior Pairing', () => {
  it('parses valid DICOM YYYYMMDD dates, rejects invalid calendar dates, and formats deltas', () => {
    expect(parseDicomDateUtcMs('20260615')).toBe(Date.UTC(2026, 5, 15));
    expect(parseDicomDateUtcMs('20260230')).toBeNull();
    expect(parseDicomDateUtcMs('2026-06-15')).toBeNull();
    expect(parseDicomDateUtcMs('')).toBeNull();

    expect(formatDicomDateIso('20260615')).toBe('2026-06-15');
    expect(formatDicomDateIso('bad-date')).toBe('bad-date');
    expect(formatDicomDateIso('')).toBe('Undated');

    expect(computePriorDeltaDays('20260615', '20251215')).toBe(182);
    expect(computePriorDeltaDays('20260615', '20260615')).toBeNull();
    expect(computePriorDeltaDays('20260615', '20260701')).toBeNull();

    expect(formatPriorDeltaLabel(182, '2025-12-15')).toBe('2025-12-15 (-182d)');
    expect(formatPriorDeltaLabel(null, '2025-12-15')).toBe('2025-12-15');
  });

  it('filters to same-patient strictly earlier imaging series and prioritizes modality, body part, and newest date', () => {
    const current = makeSeries();
    const candidates: SeriesSummary[] = [
      // Same study -> excluded
      makeSeries({ series_instance_uid: '1.2.3.100.2', study_date: '20251215' }),
      // Future / same-day -> excluded
      makeSeries({
        study_instance_uid: '1.2.3.200',
        series_instance_uid: '1.2.3.200.1',
        study_date: '20260701',
      }),
      makeSeries({
        study_instance_uid: '1.2.3.201',
        series_instance_uid: '1.2.3.201.1',
        study_date: '20260615',
      }),
      // Different patient -> excluded
      makeSeries({
        study_instance_uid: '1.2.3.300',
        series_instance_uid: '1.2.3.300.1',
        patient_id: 'OTHER-PAT',
        study_date: '20251215',
      }),
      // SR / SEG / PR -> excluded
      makeSeries({
        study_instance_uid: '1.2.3.400',
        series_instance_uid: '1.2.3.400.1',
        modality: 'SEG',
        study_date: '20251215',
      }),
      // Older modality+body-part match (ranks #2)
      makeSeries({
        study_instance_uid: '1.2.3.050',
        series_instance_uid: '1.2.3.050.1',
        study_date: '20250101',
        modality: 'CT',
        body_part_examined: 'CHEST',
      }),
      // Wrong modality / wrong body part but newer date (ranks #4)
      makeSeries({
        study_instance_uid: '1.2.3.095',
        series_instance_uid: '1.2.3.095.1',
        study_date: '20260501',
        modality: 'MR',
        body_part_examined: 'HEAD',
      }),
      // Modality match, different body part (ranks #3)
      makeSeries({
        study_instance_uid: '1.2.3.092',
        series_instance_uid: '1.2.3.092.1',
        study_date: '20260401',
        modality: 'CT',
        body_part_examined: 'ABDOMEN',
      }),
      // Best match: CT + CHEST, newest prior (20251215 -> -182d, ranks #1)
      makeSeries({
        study_instance_uid: '1.2.3.090',
        series_instance_uid: '1.2.3.090.1',
        study_date: '20251215',
        modality: 'CT',
        body_part_examined: 'CHEST',
      }),
      // Same study + series UID duplicate -> deduplicated
      makeSeries({
        study_instance_uid: '1.2.3.090',
        series_instance_uid: '1.2.3.090.1',
        study_date: '20251215',
      }),
    ];

    const matches = findPriorSeriesMatches(current, candidates);
    expect(matches.map((m) => m.series.series_instance_uid)).toEqual([
      '1.2.3.090.1',
      '1.2.3.050.1',
      '1.2.3.092.1',
      '1.2.3.095.1',
    ]);
    expect(matches[0]).toMatchObject({
      studyDateIso: '2025-12-15',
      deltaDays: 182,
      modalityMatch: true,
      bodyPartMatch: true,
    });
  });

  it('breaks ties deterministically and picks the best current-to-prior pair for a study', () => {
    const segSeries = makeSeries({
      series_instance_uid: '1.2.3.100.9',
      modality: 'SEG',
      frame_count: 16,
      is_volumetric: false,
    });
    const smallSeries = makeSeries({
      series_instance_uid: '1.2.3.100.2',
      series_number: 2,
      frame_count: 4,
      is_volumetric: false,
    });
    const mainVolSeries = makeSeries({
      series_instance_uid: '1.2.3.100.1',
      series_number: 1,
      frame_count: 64,
      is_volumetric: true,
    });

    const currentStudy: StudySummary = {
      study_instance_uid: '1.2.3.100',
      patient_id: 'pat-long-1',
      patient_name: 'Longitudinal^Patient',
      accession_number: 'ACC-2',
      study_date: '20260615',
      study_description: 'Chest CT Follow-up',
      modalities: ['CT', 'SEG'],
      max_score: null,
      series: [segSeries, smallSeries, mainVolSeries],
    };

    const priorSmall = makeSeries({
      study_instance_uid: '1.2.3.090',
      series_instance_uid: '1.2.3.090.2',
      patient_id: 'PAT-LONG-1',
      study_date: '20251215',
      frame_count: 20,
      is_volumetric: true,
    });
    const priorLarge = makeSeries({
      study_instance_uid: '1.2.3.090',
      series_instance_uid: '1.2.3.090.1',
      patient_id: 'PAT-LONG-1',
      study_date: '20251215',
      frame_count: 64,
      is_volumetric: true,
    });

    const pair = pickBestPriorForStudy(currentStudy, [
      segSeries,
      smallSeries,
      mainVolSeries,
      priorSmall,
      priorLarge,
    ]);
    expect(pair?.currentSeries.series_instance_uid).toBe('1.2.3.100.1');
    expect(pair?.priorMatch.series.series_instance_uid).toBe('1.2.3.090.1');
    expect(pair?.priorMatch.deltaDays).toBe(182);
  });
});

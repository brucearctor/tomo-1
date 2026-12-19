import { describe, expect, it } from 'vitest';
import type { SeriesSummary, StudySummary } from '../api/client';
import { computeCohortAnalytics } from '../cornerstone/cohortCharts';

function makeSeries(overrides: Partial<SeriesSummary> = {}): SeriesSummary {
  return {
    study_instance_uid: '1.2.3.1',
    series_instance_uid: '1.2.3.1.1',
    patient_id: 'PAT-1',
    patient_name: 'Doe^Jane',
    accession_number: 'ACC-1',
    study_date: '20261115',
    study_description: 'Chest CT',
    modality: 'CT',
    body_part_examined: 'CHEST',
    series_number: 1,
    series_description: 'Axial Lung',
    instance_count: 16,
    frame_count: 16,
    rows: 192,
    columns: 192,
    spacing_x_mm: 0.75,
    spacing_y_mm: 0.75,
    spacing_z_mm: 2.5,
    window_center_default: -600,
    window_width_default: 1500,
    is_volumetric: true,
    sr_text: '',
    thumbnail_url: null,
    score: null,
    ...overrides,
  };
}

describe('computeCohortAnalytics acquisition metadata', () => {
  it('computes manufacturer, protocol, institution, kernel, numeric summaries, and grouped rows', () => {
    const studies: StudySummary[] = [
      {
        study_instance_uid: '1.2.3.1',
        patient_id: 'PAT-1',
        patient_name: 'Rivera^Elena',
        accession_number: 'ACC-1',
        study_date: '20261115',
        study_description: 'CT Chest',
        modalities: ['CT'],
        max_score: null,
        series: [
          makeSeries({
            series_instance_uid: '1.2.3.1.1',
            manufacturer: 'Siemens Healthineers',
            institution_name: 'Tomo Clinical Hospital',
            protocol_name: 'CHEST_LOWDOSE',
            convolution_kernel: 'Br40f',
            slice_thickness_mm: 2.5,
            ctdi_vol: 6.4,
          }),
          makeSeries({
            series_instance_uid: '1.2.3.1.2',
            manufacturer: 'Siemens Healthineers',
            institution_name: 'Tomo Clinical Hospital',
            protocol_name: 'CHEST_LOWDOSE',
            convolution_kernel: 'Br40f',
            slice_thickness_mm: 1.5,
            ctdi_vol: 8.6,
          }),
        ],
      },
      {
        study_instance_uid: '1.2.3.2',
        patient_id: 'PAT-2',
        patient_name: 'Chen^Marcus',
        accession_number: 'ACC-2',
        study_date: '20261118',
        study_description: 'MR Brain',
        modalities: ['MR'],
        max_score: null,
        series: [
          makeSeries({
            study_instance_uid: '1.2.3.2',
            series_instance_uid: '1.2.3.2.1',
            modality: 'MR',
            body_part_examined: 'BRAIN',
            manufacturer: 'GE MEDICAL SYSTEMS',
            institution_name: 'Tomo Neuro Center',
            protocol_name: 'BRAIN_T1',
            slice_thickness_mm: 3.0,
          }),
        ],
      },
    ];

    const summary = computeCohortAnalytics(studies);
    expect(summary.manufacturers).toEqual([
      { label: 'Siemens Healthineers', count: 2, frameCount: 32, sharePct: 66.7 },
      { label: 'GE MEDICAL SYSTEMS', count: 1, frameCount: 16, sharePct: 33.3 },
    ]);
    expect(summary.protocols).toEqual([
      { label: 'CHEST_LOWDOSE', count: 2, frameCount: 32, sharePct: 66.7 },
      { label: 'BRAIN_T1', count: 1, frameCount: 16, sharePct: 33.3 },
    ]);
    expect(summary.institutions).toEqual([
      { label: 'Tomo Clinical Hospital', count: 2, frameCount: 32, sharePct: 66.7 },
      { label: 'Tomo Neuro Center', count: 1, frameCount: 16, sharePct: 33.3 },
    ]);
    expect(summary.kernels).toEqual([
      { label: 'Br40f', count: 2, frameCount: 32, sharePct: 100 },
    ]);
    expect(summary.sliceThicknessSummary).toEqual({
      count: 3,
      min: 1.5,
      median: 2.5,
      max: 3,
    });
    expect(summary.ctdiVolSummary).toEqual({
      count: 2,
      min: 6.4,
      median: 7.5,
      max: 8.6,
    });
    expect(summary.acquisitionRows).toEqual([
      {
        key: 'Siemens Healthineers\0CHEST_LOWDOSE\0Br40f',
        manufacturer: 'Siemens Healthineers',
        protocol: 'CHEST_LOWDOSE',
        kernel: 'Br40f',
        seriesCount: 2,
        medianSliceMm: 2,
        medianCtdiVol: 7.5,
      },
      {
        key: 'GE MEDICAL SYSTEMS\0BRAIN_T1\0—',
        manufacturer: 'GE MEDICAL SYSTEMS',
        protocol: 'BRAIN_T1',
        kernel: '—',
        seriesCount: 1,
        medianSliceMm: 3,
        medianCtdiVol: null,
      },
    ]);
  });

  it('returns empty acquisition analytics gracefully when metadata columns are absent', () => {
    const summary = computeCohortAnalytics([
      {
        study_instance_uid: '1.2.3.1',
        patient_id: 'PAT-1',
        patient_name: 'Legacy^Patient',
        accession_number: '',
        study_date: '20250101',
        study_description: 'Legacy CT',
        modalities: ['CT'],
        max_score: null,
        series: [makeSeries()],
      },
    ]);
    expect(summary.manufacturers).toEqual([]);
    expect(summary.protocols).toEqual([]);
    expect(summary.institutions).toEqual([]);
    expect(summary.kernels).toEqual([]);
    expect(summary.sliceThicknessSummary).toBeNull();
    expect(summary.ctdiVolSummary).toBeNull();
    expect(summary.acquisitionRows).toEqual([]);
  });
});

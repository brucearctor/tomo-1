import { describe, expect, it } from 'vitest';
import {
  EMPTY_CATALOG_STATUS,
  INITIAL_CATALOG_STATUS,
  formatCatalogSummary,
  isGenericCatalogStatus,
  resolveStatusAfterRefresh,
} from '../statusMessage';

describe('statusMessage helpers', () => {
  it('formats catalog summaries for empty and non-empty catalogs', () => {
    expect(formatCatalogSummary(0, 0)).toBe(EMPTY_CATALOG_STATUS);
    expect(formatCatalogSummary(2, 4)).toBe('Showing 2 studies (4 series).');
  });

  it('classifies generic catalog statuses accurately', () => {
    expect(isGenericCatalogStatus(INITIAL_CATALOG_STATUS)).toBe(true);
    expect(isGenericCatalogStatus(EMPTY_CATALOG_STATUS)).toBe(true);
    expect(isGenericCatalogStatus('Showing 2 studies (4 series).')).toBe(true);
    expect(isGenericCatalogStatus('Bulk tagged 4/4 series (series v2).')).toBe(false);
    expect(isGenericCatalogStatus('Prefetch completed from PACS: moved 1 prior(s).')).toBe(false);
    expect(isGenericCatalogStatus('Deleted study (2 series, 10 frames).')).toBe(false);
    expect(
      isGenericCatalogStatus('Created DICOM Secondary Capture (512×512 RGB) in Lance.'),
    ).toBe(false);
  });

  it('always overwrites with summary when preserveStatus is false', () => {
    expect(
      resolveStatusAfterRefresh('Bulk tagged 4/4 series (series v2).', 2, 4, false),
    ).toBe('Showing 2 studies (4 series).');
    expect(
      resolveStatusAfterRefresh('Deleted study (2 series, 10 frames).', 0, 0, false),
    ).toBe(EMPTY_CATALOG_STATUS);
  });

  it('preserves explicit action banners when preserveStatus is true', () => {
    const actionMessages = [
      'Bulk tagged 4/4 series (series v2).',
      'Prefetch completed from PACS: moved 2 prior(s).',
      'Deleted study (1 series, 8 frames).',
      'Created DICOM Secondary Capture (512×512 RGB) in Lance.',
    ];
    for (const msg of actionMessages) {
      expect(resolveStatusAfterRefresh(msg, 2, 4, true)).toBe(msg);
      expect(resolveStatusAfterRefresh(msg, 0, 0, true)).toBe(msg);
    }
  });

  it('updates generic catalog statuses when preserveStatus is true', () => {
    expect(resolveStatusAfterRefresh(INITIAL_CATALOG_STATUS, 2, 4, true)).toBe(
      'Showing 2 studies (4 series).',
    );
    expect(resolveStatusAfterRefresh(EMPTY_CATALOG_STATUS, 1, 3, true)).toBe(
      'Showing 1 studies (3 series).',
    );
    expect(resolveStatusAfterRefresh('Showing 2 studies (4 series).', 3, 7, true)).toBe(
      'Showing 3 studies (7 series).',
    );
    expect(resolveStatusAfterRefresh('Showing 2 studies (4 series).', 0, 0, true)).toBe(
      EMPTY_CATALOG_STATUS,
    );
  });
});

export const INITIAL_CATALOG_STATUS = 'Initializing Lance v2.2 catalog...';
export const EMPTY_CATALOG_STATUS = 'No matching studies in Lance catalog.';

export function formatCatalogSummary(studyCount: number, seriesCount: number): string {
  return studyCount === 0
    ? EMPTY_CATALOG_STATUS
    : `Showing ${studyCount} studies (${seriesCount} series).`;
}

export function isGenericCatalogStatus(status: string): boolean {
  return (
    status === INITIAL_CATALOG_STATUS ||
    status === EMPTY_CATALOG_STATUS ||
    status.startsWith('Showing ')
  );
}

export function resolveStatusAfterRefresh(
  previousStatus: string,
  studyCount: number,
  seriesCount: number,
  preserveStatus: boolean,
): string {
  const summary = formatCatalogSummary(studyCount, seriesCount);
  if (preserveStatus && !isGenericCatalogStatus(previousStatus)) {
    return previousStatus;
  }
  return summary;
}

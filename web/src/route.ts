/**
 * The view the URL fragment names: `#job=<id>` shows one job, anything else the overview. The
 * server has no route that lists jobs, so the fragment is what a reload finds a job by
 * (design 9.6). It never reaches the server.
 */

/** The fragment that shows the job. */
export const jobFragment = (jobId: string): string => `job=${jobId}`;

/**
 * The job `hash` (`location.hash`) names, or null for the overview. A value that is not empty is
 * passed on as it is: the job view says when it is no job ID.
 */
export function jobOfFragment(hash: string): string | null {
  return new URLSearchParams(hash.slice(1)).get('job') || null;
}

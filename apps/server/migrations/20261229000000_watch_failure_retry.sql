-- KYO-1083: a scheduled watch that fails gets one second try, and at most one
-- failure email per failing streak.
--
-- watches.retry_pending       the watch's next scheduled run is the second try
--                             of a failed scheduled run
-- watches.failure_notified    a failure email was sent for the current failing
--                             streak; cleared by a successful run
-- watch_executions.is_scheduled  the run came from the scheduler, not Run now
-- watch_executions.is_retry      this execution is the second try
ALTER TABLE watches ADD COLUMN retry_pending boolean NOT NULL DEFAULT false;
ALTER TABLE watches ADD COLUMN failure_notified boolean NOT NULL DEFAULT false;
ALTER TABLE watch_executions ADD COLUMN is_scheduled boolean NOT NULL DEFAULT false;
ALTER TABLE watch_executions ADD COLUMN is_retry boolean NOT NULL DEFAULT false;

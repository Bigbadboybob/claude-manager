-- Phase 2 #20 (EP-BIG-WINDOW-NO-HOL-1209): a request may name the earliest time
-- it may be placed. Until then it is listed in the queue but holds no box and is
-- invisible to placement, extension and idle checks.
ALTER TABLE compute_leases ADD COLUMN IF NOT EXISTS start_after timestamptz;

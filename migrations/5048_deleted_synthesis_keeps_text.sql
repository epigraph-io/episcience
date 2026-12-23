-- 5048_deleted_synthesis_keeps_text.sql -- a completed synthesis can be
-- soft-deleted.
--
-- `syntheses_check` and `syntheses_check1` (5032) said that a row has a
-- narrative, and a completion time, exactly when its status is `complete`.
-- `DELETE /syntheses/{id}` sets the status to `deleted` and keeps the row, so
-- both refused every completed synthesis. A `deleted` row may now carry both
-- or neither; for every other status the rule is unchanged.
--
-- No row changes: each new CHECK accepts everything the old one accepted.
-- Undo (operator request only): docs/runbooks/5048-undo.sql.

SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

ALTER TABLE public.syntheses
    DROP CONSTRAINT syntheses_check,
    DROP CONSTRAINT syntheses_check1,
    ADD CONSTRAINT syntheses_check
        CHECK (status = 'deleted' OR (status = 'complete') = (narrative IS NOT NULL)),
    ADD CONSTRAINT syntheses_check1
        CHECK (status = 'deleted' OR (status = 'complete') = (completed_at IS NOT NULL));

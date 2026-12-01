-- Import "Create user with": the plan the imported account gets.
ALTER TABLE migration_transfers
    -- This plan; when NULL, see account_plan_by_name, then the default plan.
    ADD COLUMN account_plan_id uuid REFERENCES plans (id) ON DELETE SET NULL,
    -- Use the plan here whose name matches the account's plan on the old panel, when there is one.
    ADD COLUMN account_plan_by_name boolean NOT NULL DEFAULT false;

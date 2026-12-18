-- The original migration only provisioned January through March 2026.
SELECT create_audit_log_partition(month_start::date)
FROM generate_series(date_trunc('month', CURRENT_DATE) - interval '1 month',
                     date_trunc('month', CURRENT_DATE) + interval '12 months',
                     interval '1 month') month_start;

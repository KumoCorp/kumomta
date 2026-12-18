-- Minimal source policy used by spool_write_stopped tests.
--
-- The goal is to exercise the rocksdb spool backend deterministically
-- in the configuration an operator would actually deploy:
-- paranoid_checks left at its default (off), so rocksdb's normal
-- silent-drop behavior on a corrupt SST applies.  The test relies on
-- the fact that a corruption discovered during compaction still
-- increments rocksdb.background-errors even when paranoid_checks is
-- off, which is what the load-shedding gate latches on.
--
-- error_latch_duration is shortened so the gate engages within test
-- timescales rather than 15 seconds of real time.  All other rocksdb
-- tuning is just to drive the database through its flush/compact
-- lifecycle in a handful of writes.
--
-- example.com is routed to the maildir sink so that any messages
-- accepted before the load-shedding gate latches do not escape the
-- test sandbox.
local kumo = require 'kumo'

local TEST_DIR = os.getenv 'KUMOD_TEST_DIR'
local SINK_PORT = tonumber(os.getenv 'KUMOD_SMTP_SINK_PORT')
-- Tests that inject filesystem faults place the spool under a directory they
-- know before the daemon starts, to scope the fault to it. Falls back to
-- TEST_DIR otherwise.
local SPOOL_DIR = os.getenv 'KUMOD_ROCKS_SPOOL_DIR' or TEST_DIR

kumo.on('init', function()
  -- The default paths for these point under /var/spool and would
  -- otherwise mutate (or fail to access) real production locations.
  kumo.configure_accounting_db_path(TEST_DIR .. '/accounting.db')
  kumo.aaa.configure_acct_log {
    log_dir = TEST_DIR .. '/acct',
    max_segment_duration = '1s',
  }
  kumo.configure_local_logs {
    log_dir = TEST_DIR .. '/logs',
    max_segment_duration = '1s',
  }

  kumo.start_esmtp_listener {
    listen = '127.0.0.1:0',
    relay_hosts = { '0.0.0.0/0' },
    -- Pinning the hostname removes the only source of variance in
    -- the SMTP responses, so the test can assert on exact strings
    -- rather than substrings.
    hostname = 'kumo.test',
  }

  kumo.start_http_listener {
    listen = '127.0.0.1:0',
  }

  local rocks_params = {
    -- Tiny write_buffer_size forces fast SST production so that the
    -- test can drive rocksdb through its flush/compact lifecycle in
    -- a handful of writes.  A test that wants freshly-written data to
    -- stay in the WAL (rather than being flushed to an SST) raises
    -- this via KUMOD_ROCKS_WRITE_BUFFER_SIZE.
    write_buffer_size = tonumber(os.getenv 'KUMOD_ROCKS_WRITE_BUFFER_SIZE')
      or 4096,
    -- How long the load-shedding gate stays latched once it opens.
    -- Overridable via KUMOD_ROCKS_ERROR_LATCH_DURATION.
    error_latch_duration = os.getenv 'KUMOD_ROCKS_ERROR_LATCH_DURATION'
      or '2s',
    -- A small value makes a few stalled stores enough to fill the write
    -- queue. Unset, the default applies.
    max_pending_writes = tonumber(os.getenv 'KUMOD_ROCKS_MAX_PENDING_WRITES'),
    error_unlatch_duration = os.getenv 'KUMOD_ROCKS_ERROR_UNLATCH_DURATION'
      or '5m',
    -- Tests that exercise the backpressure timeout shorten this: a stalled
    -- write then gives up quickly instead of waiting the 30s default.
    store_deadline = os.getenv 'KUMOD_ROCKS_STORE_DEADLINE' or '30s',
  }

  -- Building these paths under SPOOL_DIR, rather than the daemon's own
  -- TEST_DIR, lets a fault-injecting test relocate the spool under a
  -- directory it controls and fault the whole thing without needing to
  -- know these subdirectory names.
  kumo.define_spool {
    name = 'data',
    path = SPOOL_DIR .. '/data-spool',
    kind = 'RocksDB',
    rocks_params = rocks_params,
  }
  kumo.define_spool {
    name = 'meta',
    path = SPOOL_DIR .. '/meta-spool',
    kind = 'RocksDB',
    rocks_params = rocks_params,
  }
end)

kumo.on('smtp_server_message_received', function(msg)
  -- Tests set a per-message expiry via an X-Schedule header.
  msg:import_scheduling_header 'X-Schedule'
end)

kumo.on('get_queue_config', function(domain, tenant, campaign, routing_domain)
  -- Route example.com to the local maildir sink so any messages
  -- accepted by the test do not leak to the public internet.
  return kumo.make_queue_config {
    protocol = {
      smtp = {
        mx_list = { 'localhost:' .. SINK_PORT },
      },
    },
  }
end)

kumo.on('get_egress_path_config', function(domain, source_name, _site_name)
  -- Override the default prohibited_hosts so the sink running on
  -- 127.0.0.1 is reachable.  enable_tls = OpportunisticInsecure
  -- skips strict cert validation so the dispatcher gets far enough
  -- to load the message data from spool, which is the code path
  -- this test needs to exercise to surface a missing SST.
  local params = {
    prohibited_hosts = {},
    enable_tls = 'OpportunisticInsecure',
  }
  -- KUMOD_EGRESS_CONNECTION_LIMIT and/or KUMOD_EGRESS_MAX_MESSAGE_RATE, when
  -- set, throttle delivery. Unset, delivery is unthrottled.
  local conn_limit = tonumber(os.getenv 'KUMOD_EGRESS_CONNECTION_LIMIT')
  if conn_limit then
    params.connection_limit = conn_limit
  end
  local max_rate = os.getenv 'KUMOD_EGRESS_MAX_MESSAGE_RATE'
  if max_rate then
    params.max_message_rate = max_rate
  end
  return kumo.make_egress_path(params)
end)

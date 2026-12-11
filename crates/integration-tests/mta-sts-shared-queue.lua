-- The test domains share one MX and ready queue but not necessarily a TLS policy.
local kumo = require 'kumo'

local TEST_DIR = os.getenv 'KUMOD_TEST_DIR'
local SINK_PORT = tonumber(os.getenv 'KUMOD_SMTP_SINK_PORT')
local FAILURE_BACKLOG = os.getenv 'KUMOD_TEST_STS_FAILURE_BACKLOG'

kumo.on('init', function()
  kumo.configure_accounting_db_path(TEST_DIR .. '/accounting.db')

  kumo.start_esmtp_listener {
    listen = '127.0.0.1:0',
    relay_hosts = { '0.0.0.0/0' },
  }

  kumo.start_http_listener {
    listen = '127.0.0.1:0',
  }

  kumo.configure_local_logs {
    log_dir = TEST_DIR .. '/logs',
    max_segment_duration = '1s',
  }

  kumo.define_spool {
    kind = 'RocksDB',
    name = 'data',
    path = TEST_DIR .. '/data-spool',
  }

  kumo.define_spool {
    kind = 'RocksDB',
    name = 'meta',
    path = TEST_DIR .. '/meta-spool',
  }

  kumo.dns.configure_test_resolver {
    [[
$ORIGIN nopolicy.example.com.
@    600 MX 10 shared.example.com.
]],
    [[
$ORIGIN enforce.example.com.
@    600 MX 10 shared.example.com.
]],
    [[
$ORIGIN shared.example.com.
@    600 A  127.0.0.1
]],
  }

  kumo.dns.configure_test_mta_sts {
    ['enforce.example.com'] = [[
version: STSv1
mode: enforce
mx: shared.example.com
max_age: 86400
]],
  }
end)

if FAILURE_BACKLOG then
  kumo.on('requeue_message', function(msg)
    if msg:recipient().email ~= 'first@enforce.example.com' or msg:num_attempts() ~= 0 then
      return
    end
    -- This dispatcher still holds the only connection slot. Queue the next
    -- enforce message and its permissive sibling in FIFO order before it exits.
    for _, recipient in ipairs { 'second@enforce.example.com', 'queued@nopolicy.example.com' } do
      kumo.inject_message(kumo.make_message(msg:sender().email, recipient, msg:get_data()))
    end
  end)
end

kumo.on('get_queue_config', function(domain)
  -- Returning nil as the protocol makes kumod resolve real MX records for
  -- the domain instead of a stubbed route.
  return kumo.make_queue_config {
    protocol = nil,
    -- The backlog tests observe first attempts, not scheduled retries.
    retry_interval = FAILURE_BACKLOG and '1 minute' or '2s',
  }
end)

kumo.on('get_egress_path_config', function(domain)
  return kumo.make_egress_path {
    enable_tls = 'Opportunistic',
    connection_limit = FAILURE_BACKLOG and 1,
    prohibited_hosts = {},
    -- There is no real MTA on port 25 for the resolved MX host.
    -- Redirect delivery to the local sink listener instead.
    smtp_port = SINK_PORT,
    enable_mta_sts = true,
  }
end)

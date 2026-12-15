-- The test domains share one MX and ready queue but not necessarily a TLS policy.
local kumo = require 'kumo'

local TEST_DIR = os.getenv 'KUMOD_TEST_DIR'
local SINK_PORT = tonumber(os.getenv 'KUMOD_SMTP_SINK_PORT')
local FAILURE_BACKLOG = os.getenv 'KUMOD_TEST_STS_FAILURE_BACKLOG'

local ENFORCE = [[
version: STSv1
mode: enforce
mx: shared.example.com
max_age: 86400
]]

local function set_policies(refresh_policy)
  kumo.dns.configure_test_mta_sts {
    ['enforce.example.com'] = ENFORCE,
    ['refresh.example.com'] = refresh_policy,
  }
end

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
$ORIGIN refresh.example.com.
@    600 MX 10 shared.example.com.
]],
    [[
$ORIGIN shared.example.com.
@    600 A  127.0.0.1
]],
  }

  set_policies [[
version: STSv1
mode: none
max_age: 1
]]
end)

kumo.on('smtp_server_message_received', function(msg)
  local recipient = msg:recipient()
  if
    recipient.domain == 'refresh.example.com' and recipient.user == 'second'
  then
    set_policies(ENFORCE)
    -- Admit the next message after normal MX cache expiry, without flushing
    -- the ready queue, its cached name, or its live connection.
    for _ = 1, 100 do
      if kumo.dns.lookup_mx(recipient.domain).mta_sts == 'Enforce' then
        return
      end
      kumo.time.sleep(0.1)
    end
    error 'updated MTA-STS policy did not become visible'
  end
end)

if FAILURE_BACKLOG then
  kumo.on('requeue_message', function(msg)
    if
      msg:recipient().email ~= 'first@enforce.example.com'
      or msg:num_attempts() ~= 0
    then
      return
    end
    -- This dispatcher still holds the only connection slot. Queue the next
    -- enforce message and its permissive sibling in FIFO order before it exits.
    for _, recipient in ipairs {
      'second@enforce.example.com',
      'queued@nopolicy.example.com',
    } do
      kumo.inject_message(
        kumo.make_message(msg:sender().email, recipient, msg:get_data())
      )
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
  local handoff_tls = os.getenv 'KUMOD_SHARED_MX_TLS'
  return kumo.make_egress_path {
    enable_tls = handoff_tls or 'Opportunistic',
    tls_prefer_openssl = handoff_tls and true, -- Use the handoff test's CA.
    connection_limit = (handoff_tls or FAILURE_BACKLOG) and 1,
    consecutive_connection_failures_before_delay = FAILURE_BACKLOG and 0,
    remember_broken_tls = os.getenv 'KUMOD_TEST_REMEMBER_BROKEN_TLS',
    idle_timeout = handoff_tls and '1 minute',
    prohibited_hosts = {},
    -- There is no real MTA on port 25 for the resolved MX host.
    -- Redirect delivery to the local sink listener instead.
    smtp_port = SINK_PORT,
    enable_mta_sts = true,
  }
end)

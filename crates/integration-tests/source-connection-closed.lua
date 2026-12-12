-- Source policy for the smtp_server_connection_closed integration test.
local kumo = require 'kumo'

local TEST_DIR = os.getenv 'KUMOD_TEST_DIR'

kumo.on('init', function()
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
end)

kumo.on('smtp_server_connection_accepted', function(conn_meta)
  conn_meta:set_meta('test_closed_marker', 'accepted')
end)

kumo.on('smtp_server_mail_from', function(sender)
  if tostring(sender) == 'disconnect-me@example.com' then
    kumo.reject(421, 'disconnecting you')
  end
end)

kumo.on('smtp_server_connection_closed', function(conn_meta, reason)
  local f = assert(io.open(TEST_DIR .. '/connection_closed.log', 'a'))
  f:write(
    string.format(
      '%s %s %s\n',
      tostring(conn_meta:get_meta 'test_closed_marker'),
      reason.kind,
      tostring(reason.code)
    )
  )
  f:close()
end)

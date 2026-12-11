local kumo = require 'kumo'
-- This config acts as a sink that will discard all received mail

local TEST_DIR = os.getenv 'KUMOD_TEST_DIR'

--- Returns the JSON list held in environment variable `name`, or nil if
--- that variable is not set.
function json_list_from_env(name)
  local value = os.getenv(name)
  if value == nil then
    return nil
  end
  return kumo.serde.json_parse(value)
end

kumo.on('init', function()
  kumo.configure_accounting_db_path ':memory:'
  kumo.aaa.configure_acct_log {
    log_dir = TEST_DIR .. '/acct',
    max_segment_duration = '1s',
  }

  kumo.start_esmtp_listener {
    listen = '127.0.0.1:0',
    relay_hosts = { '0.0.0.0/0' },
    smtp_auth_mechanisms = json_list_from_env 'KUMOD_SMTP_AUTH_MECHANISMS',
    smtp_auth_mechanisms_without_tls = json_list_from_env 'KUMOD_SMTP_AUTH_MECHANISMS_WITHOUT_TLS',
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

kumo.on('smtp_server_message_received', function(msg)
  -- Accept and discard all messages
  msg:set_meta('queue', 'null')
end)

function simple_auth_check(user, password)
  local password_database = {
    ['daniel'] = 'tiger',
  }
  if password == '' then
    return false
  end
  return password_database[user] == password
end

kumo.on('http_server_validate_auth_basic', function(user, password)
  return simple_auth_check(user, password)
end)

kumo.on(
  'smtp_server_auth_plain',
  function(authz, authc, password, conn_meta, mechanism)
    print(
      string.format(
        "AUTH %s: authz='%s' authc='%s' pass='%s'",
        mechanism,
        authz,
        authc,
        password
      )
    )
    if not simple_auth_check(authc, password) then
      return false
    end
    if mechanism == 'LOGIN' then
      return {
        identities = {
          { identity = authc, context = 'SmtpAuthLogin' },
        },
      }
    end
    return {
      identities = {
        { identity = authz, context = 'SmtpAuthPlainAuthorization' },
        { identity = authc, context = 'SmtpAuthPlainAuthentication' },
      },
    }
  end
)

local kumo = require 'kumo'

local function new_msg(content)
  return kumo.make_message('sender@example.com', 'recip@example.com', content)
end

local function counter(metrics, name)
  local c = metrics[name]
  return c and c.value or 0
end

local msg = new_msg 'Subject: hello\r\nFrom: a@example.com\r\n\r\nHello'

msg:get_all_headers()
local metrics = kumo.prometheus_metrics()
assert(counter(metrics, 'message_header_parse_cache_miss') == 1)
assert(counter(metrics, 'message_header_parse_cache_hit') == 0)

msg:get_all_headers()
metrics = kumo.prometheus_metrics()
assert(counter(metrics, 'message_header_parse_cache_miss') == 1)
assert(counter(metrics, 'message_header_parse_cache_hit') == 1)

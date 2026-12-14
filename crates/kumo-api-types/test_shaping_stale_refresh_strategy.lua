local kumo = require 'kumo'
package.path = 'assets/?.lua;' .. package.path
local shaping = require 'policy-extras.shaping'

local path = os.tmpname()
local f = assert(io.open(path, 'w'))
assert(f:write [[
["default"]
connection_limit = 10
]])
f:close()

local shaper = shaping:setup_with_automation {
  no_default_files = true,
  extra_files = { path },
  allow_stale_shaping_data = true,
}

kumo.on('main', function()
  local skip_make = true
  local params = shaper.get_egress_path_config(
    'example.com',
    'unspecified',
    'example.com',
    skip_make
  )
  -- The helper must not select Epoch here: with stale shaping data allowed,
  -- the cache does not follow the config epoch.
  assert(
    params.refresh_strategy ~= 'Epoch',
    'expected the helper to leave refresh_strategy unset, got '
      .. tostring(params.refresh_strategy)
  )
  print 'shaping stale refresh strategy test OK'
end)

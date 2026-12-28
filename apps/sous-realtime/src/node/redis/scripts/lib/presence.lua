-- The presence of a channel has a field for each client. Its value is 1 or 0 for whether others learn
-- when the client leaves, the length of the ID of the user in bytes, a colon, that ID, and what others
-- see of the client. `info` in `presence.rs` reads it too.
local function users_of(channel)
  return prefix .. ':users:' .. channel
end

local function enter(channel, node, client, user, announces, info)
  local value = announces .. #user .. ':' .. user .. info
  if set('p:' .. channel, node, client, value) then
    redis.call('HINCRBY', users_of(channel), user, 1)
  end
end

-- Returns whether others learn about it, and what they see of the client.
local function exit(channel, node, client)
  local value = unset('p:' .. channel, node, client)
  if not value then
    return false
  end
  local announces, len, rest = string.match(value, '^(%d)(%d+):(.*)$')
  local user = string.sub(rest, 1, tonumber(len))
  if redis.call('HINCRBY', users_of(channel), user, -1) <= 0 then
    redis.call('HDEL', users_of(channel), user)
  end
  return announces == '1', string.sub(rest, tonumber(len) + 1)
end

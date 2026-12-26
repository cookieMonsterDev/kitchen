-- Returns the true status of a user, the last time and whether it is hidden from others.
-- ARGV: user, statuses as JSON, and 1 to hide it before that, 0 to show it, or nothing.
local user, names = ARGV[1], cjson.decode(ARGV[2])
local key = about(user)
local was_hidden = redis.call('HEXISTS', key, 'hidden') == 1
if ARGV[3] == '1' and not was_hidden then
  local is_active = status_of(user, names) == names[1]
  local last = redis.call('HGET', key, 'last') or ''
  redis.call('HSET', key, 'hidden', is_active and math.floor(now() / 1000) or last)
  redis.call('HDEL', key, 'shown')
elseif ARGV[3] == '0' then
  redis.call('HDEL', key, 'hidden')
  -- A node that did not learn it must not hide the user again. But when Redis comes back with older
  -- data, the user may have been hidden since then.
  redis.call('HSET', key, 'shown', redis.call('GET', prefix .. ':runs'))
end
local is_hidden = redis.call('HEXISTS', key, 'hidden') == 1
local status, last = tell(user, names)
if is_hidden ~= was_hidden then
  -- Nodes that do not know yet what watchers may see now show the user offline without a time.
  share_hidden(user, is_hidden)
end
return { status, last, is_hidden and 1 or 0 }

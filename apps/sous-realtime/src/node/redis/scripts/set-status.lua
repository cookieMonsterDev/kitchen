-- Sets the status that a user has on one node, which is empty when the user has left it.
-- ARGV: user, node, statuses as JSON, 1 or 0 for whether the backend learns who is online, status, when
-- the user last had the first one, or nothing, and 1 or 0 for whether the node knows a hidden user.
local user, node, names, has_webhook, status, last, was_hidden = unpack(ARGV)
if is_known(node) then
  local hidden, shown = unpack(redis.call('HMGET', about(user), 'hidden', 'shown'))
  local is_hidden = hidden ~= false
  if was_hidden == '1' and not hidden and shown ~= redis.call('GET', prefix .. ':runs') then
    -- Redis has lost it. It also does not know any more since when.
    redis.call('HSET', about(user), 'hidden', '')
  elseif is_hidden ~= (was_hidden == '1') then
    share_hidden(user, is_hidden)
  end
  set_status(user, node, cjson.decode(names), has_webhook, status, last)
end

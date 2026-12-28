-- How long Redis remembers a user who is offline. Until then it can also forget the user to get memory,
-- but never somebody who is hidden.
local MEMORY = 30 * 24 * 3600

local function about(user)
  return prefix .. ':status:' .. user
end

-- The status that comes first in the list, among those that the nodes have for the user. Empty for
-- somebody who is offline.
local function status_of(user, names)
  local ranks = {}
  for rank, name in ipairs(names) do
    ranks[name] = rank
  end
  local best, best_rank = '', math.huge
  for _, node in ipairs(nodes_of('s:' .. user)) do
    local name = redis.call('HGET', part_of('s:' .. user, node), 'status')
    -- Another node can have a newer list.
    local rank = ranks[name] or #names + 1
    if name and rank < best_rank then
      best, best_rank = name, rank
    end
  end
  return best
end

-- What is true about a user: the status, when the user last had the first one of the list, or nothing
-- while it is that one, and whether others may not know it. Then what watchers may see of that, and
-- what they were told last: the time, a space and the status.
local function look_at(user, names)
  local status = status_of(user, names)
  local last_active, hidden, told = unpack(redis.call('HMGET', about(user), 'last', 'hidden', 'told'))
  if not last_active or status == names[1] then
    last_active = ''
  end
  -- Others go on to see somebody who went offline when it was hidden.
  local seen = hidden and hidden .. ' ' or last_active .. ' ' .. status
  return status, last_active, hidden ~= false, seen, told or ' '
end

-- Tells the watchers if what they may see has changed. Returns the status and the last active time.
local function tell(user, names)
  local status, last_active, is_hidden, seen, told = look_at(user, names)
  local key = about(user)
  if seen ~= told then
    redis.call('HSET', key, 'told', seen)
    send('u:' .. user, '', seen)
  end
  if status == '' and not is_hidden then
    redis.call('EXPIRE', key, MEMORY)
  else
    redis.call('PERSIST', key)
  end
  return status, last_active
end

-- Tells all nodes whether a user is hidden. They say it again when Redis has lost it.
local function share_hidden(user, is_hidden)
  send('nodes', cjson.encode({ Hidden = { user = user, is_hidden = is_hidden } }), '\n')
end

-- `has_webhook` is 1 if the backend has to learn whether the user is online. `last_sign` is that of the
-- node when it is gone, in seconds.
local function set_status(user, node, names, has_webhook, status, last, last_sign)
  local thing = 's:' .. user
  local was_there = is_there(thing)
  if status == '' then
    local earlier = unset(thing, node, 'status')
    if last_sign and earlier == names[1] then
      last = last_sign
    end
  else
    set(thing, node, 'status', status)
  end
  local known = tonumber(redis.call('HGET', about(user), 'last') or 0)
  if last ~= '' and tonumber(last) > known then
    redis.call('HSET', about(user), 'last', last)
  end
  if has_webhook == '1' and is_there(thing) ~= was_there then
    check(thing, 0)
  end
  tell(user, names)
end

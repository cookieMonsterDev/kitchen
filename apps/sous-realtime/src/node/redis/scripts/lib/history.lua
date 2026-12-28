-- The ID of a message in the history.
local function id(offset)
  return string.format('%.0f-0', offset)
end

-- Removes the messages of the history that are older than the TTL, which are at its start. `last` is the
-- offset of the last message. Messages can be large, so this reads only a few to see their times.
-- Returns the size of the message that was the oldest, or nothing without any.
local function trim(history, last, ttl)
  local oldest = now() - ttl
  local function look(from)
    local entry = redis.call('XRANGE', history, from, '+', 'COUNT', 1)[1]
    if entry then
      local offset = tonumber(string.match(entry[1], '^%d+'))
      return offset, tonumber(entry[2][2]) > oldest, #entry[2][4]
    end
  end
  local old, is_young, size = look('-')
  if not old or is_young then
    return size
  end
  local young = last + 1
  while young - old > 1 do
    local middle = math.floor((old + young) / 2)
    local _, is_middle_young = look(id(middle))
    if is_middle_young then
      young = middle
    else
      old = middle
    end
  end
  redis.call('XTRIM', history, 'MINID', id(young))
  return size
end

-- The epoch and the offset of the channel, which are remembered for the TTL from now.
local function position_of(key, history, new_epoch, first_ttl, ttl)
  local position = redis.call('HMGET', key, 'epoch', 'offset')
  if not position[1] then
    position = { new_epoch, 0 }
    -- This comes first, because Redis can refuse only the first change.
    redis.call('HSET', key, 'epoch', new_epoch, 'offset', 0)
    -- Redis can remove one key without the other when its memory is full.
    redis.call('DEL', history)
  end
  local offset = tonumber(position[2])
  redis.call('PEXPIRE', key, offset == 0 and first_ttl or ttl)
  return position[1], offset
end

-- Offsets and messages in turn, up to about this many bytes, but at least one message. Also returns how
-- many bytes they take in the reply to a client: about 40 more for each, for the offset and the names
-- of the fields, as in `Publication::size`.
-- Redis loads whole messages, and does nothing else meanwhile. So a batch has only as many as still fit
-- if they are as large as those before. For the first one that is `size`, which `trim` returns. Large
-- ones can follow small ones, so it has at most 8, and a read never loads more than 8 messages that it
-- does not return.
local function read(history, command, from, to, count, max_bytes, size)
  local found, bytes = {}, 0
  count = count < 0 and math.huge or count
  local batch = math.min(8, count, math.ceil(max_bytes / ((size or 0) + 40)))
  while count > 0 and bytes < max_bytes do
    local entries = redis.call(command, history, from, to, 'COUNT', batch)
    for _, entry in ipairs(entries) do
      bytes = bytes + #entry[2][4] + 40
      if bytes > max_bytes and #found > 0 then
        return found, bytes
      end
      found[#found + 1] = tonumber(string.match(entry[1], '^%d+'))
      found[#found + 1] = entry[2][4]
    end
    if #entries < batch then
      return found, bytes
    end
    from = '(' .. entries[batch][1]
    count = count - batch
    local average = bytes / (#found / 2)
    batch = math.min(8, count, math.ceil((max_bytes - bytes) / average))
  end
  return found, bytes
end

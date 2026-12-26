-- Adds a message to the history, unless it was published before, and sends it to the nodes.
-- Returns the offset and the epoch, which are 0 and empty without a history.
-- KEYS: position, history, topic, and that of the idempotency key if there is one.
-- ARGV: message, new epoch, size of the history or 0, its TTL, TTL of the position, version, epoch
-- of the version, TTL of the idempotency key. TTLs are in milliseconds, and versions have 20 digits.
local position, history, topic, once = unpack(KEYS)
local message, epoch, size, history_ttl, position_ttl, version, version_epoch, once_ttl = unpack(ARGV)
size = tonumber(size)

if once then
  local earlier = redis.call('HMGET', once, 'offset', 'epoch')
  if earlier[1] then
    return { tonumber(earlier[1]), earlier[2] }
  end
end

local offset = 0
if size == 0 then
  epoch = ''
else
  epoch, offset = position_of(position, history, epoch, position_ttl, position_ttl)
  if version ~= string.rep('0', 20) then
    local last, last_epoch = unpack(redis.call('HMGET', position, 'version', 'version_epoch'))
    local is_comparable = version_epoch == '' or version_epoch == last_epoch
    if last and is_comparable and version <= last then
      return { offset, epoch }
    end
    redis.call('HSET', position, 'version', version, 'version_epoch', version_epoch)
  end
  offset = offset + 1
  redis.call('HSET', position, 'offset', offset)
  local time = string.format('%.0f', now())
  redis.call('XADD', history, 'MAXLEN', '=', size, id(offset), 'time', time, 'message', message)
  redis.call('PEXPIRE', history, history_ttl)
end

if once then
  redis.call('HSET', once, 'offset', offset, 'epoch', epoch)
  redis.call('PEXPIRE', once, once_ttl)
end
redis.call('PUBLISH', topic, string.format('p %.0f %s ', offset, epoch) .. message)
return { offset, epoch }

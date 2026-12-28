-- Adds clients to the presence of channels, or replaces what is known about them.
-- ARGV: node, then for each client: channel, client, its user, 1 or 0 for whether others learn when it is
-- gone, what others see of it, and 1 if the client was here before an interruption.
local node = ARGV[1]
if not is_known(node) then
  return
end
for index = 2, #ARGV, 6 do
  local channel, client, user, announces, info, returns = unpack(ARGV, index, index + 5)
  local thing = 'p:' .. channel
  local is_announced = returns == '1' and announces == '1'
  if is_announced and not is_elsewhere(nodes_of(thing), thing, node, client) then
    -- The node was given up in the meantime, and others have learned that the client is gone.
    send('c:' .. channel, 'j 0  ', info)
  end
  enter(channel, node, client, user, announces, info)
end

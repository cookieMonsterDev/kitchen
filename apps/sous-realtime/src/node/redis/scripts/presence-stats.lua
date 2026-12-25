-- Returns the numbers of clients and users in a channel. ARGV: channel.
local clients, thing = 0, 'p:' .. ARGV[1]
for _, node in ipairs(nodes_of(thing)) do
  clients = clients + redis.call('HLEN', part_of(thing, node))
end
return { clients, redis.call('HLEN', users_of(ARGV[1])) }

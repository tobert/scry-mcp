# Graph algorithms with networkx on a classic social network.
G = nx.karate_club_graph()
display(nx.shortest_path(G, 0, 33))
centrality = nx.betweenness_centrality(G)
top = sorted(centrality, key=centrality.get, reverse=True)[:3]
{node: round(centrality[node], 3) for node in top}

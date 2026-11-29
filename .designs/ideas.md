# Ideas

- huffman encoding during streaming. During encoding the table can be constructed.
- add loops (encoding would take consideration as a frame would have two entry points)

Related to planner I see two planners. One where is a resource stored on disk, and where can the resource be loaded in ram. In future I expect that when loading a resource multiple times it will always be loaded to the same ram-space so the encoder can already take advantege of static memory addresses.

Biggest reduction of memory can be achieved by optimizing the charmap.
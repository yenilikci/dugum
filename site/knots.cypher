CREATE CONSTRAINT FOR (k:Knot) REQUIRE (k.name) IS UNIQUE;
CREATE CONSTRAINT FOR (j:Job) REQUIRE (j.name) IS UNIQUE;
UNWIND [
  ['Overhand knot', 'stopper'], ['Figure-eight knot', 'stopper'],
  ['Reef knot', 'binding'], ['Constrictor knot', 'binding'],
  ['Bowline', 'loop'], ['Figure-eight loop', 'loop'], ['Alpine butterfly', 'loop'],
  ['Sheet bend', 'bend'], ['Zeppelin bend', 'bend'], ['Double fisherman\'s', 'bend'],
  ['Clove hitch', 'hitch'], ['Prusik', 'hitch'], ['Taut-line hitch', 'hitch']
] AS row CREATE (:Knot {name: row[0], kind: row[1]});
UNWIND ['Climbing', 'Sailing', 'Camping', 'Parcels'] AS name CREATE (:Job {name: name});
UNWIND [
  ['Figure-eight loop', 'Climbing'], ['Alpine butterfly', 'Climbing'], ['Double fisherman\'s', 'Climbing'],
  ['Clove hitch', 'Climbing'], ['Prusik', 'Climbing'], ['Bowline', 'Sailing'], ['Sheet bend', 'Sailing'],
  ['Clove hitch', 'Sailing'], ['Figure-eight knot', 'Sailing'], ['Reef knot', 'Sailing'],
  ['Taut-line hitch', 'Camping'], ['Bowline', 'Camping'], ['Clove hitch', 'Camping'],
  ['Reef knot', 'Parcels'], ['Constrictor knot', 'Parcels']
] AS row MATCH (k:Knot {name: row[0]}), (j:Job {name: row[1]}) CREATE (k)-[:GOOD_FOR]->(j);
UNWIND [
  ['Figure-eight loop', 'Figure-eight knot'], ['Reef knot', 'Overhand knot'], ['Zeppelin bend', 'Overhand knot'],
  ['Double fisherman\'s', 'Overhand knot'], ['Constrictor knot', 'Clove hitch'], ['Prusik', 'Double fisherman\'s'],
  ['Figure-eight knot', 'Overhand knot']
] AS row MATCH (a:Knot {name: row[0]}), (b:Knot {name: row[1]}) CREATE (a)-[:BUILDS_ON]->(b);
MATCH (a:Knot {name: 'Sheet bend'}), (b:Knot {name: 'Bowline'}) CREATE (a)-[:SAME_SHAPE_AS]->(b);

#!/usr/bin/perl
use strict;
use warnings;

my $q = $ENV{QUERY_STRING} // '';
my ($name) = $q =~ /name=([^&]*)/;
$name = 'world' unless defined $name && length $name;
$name =~ s/[<>&"']//g;
my $body = do { local $/; <STDIN> } // '';
$body =~ s/[<>&"']//g;

print "Content-Type: text/html; charset=utf-8\r\n\r\n";
print "<!DOCTYPE html><html><body><h1>Hello from Perl, $name!</h1>";
print "<p>method: $ENV{REQUEST_METHOD}, body: $body</p></body></html>\n";
